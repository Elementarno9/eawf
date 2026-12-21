//! The hash-chained append log: the `state` stream in one file, the `run`
//! stream in one file per UTC month, the record caps, and the full chain
//! check.
//!
//! Every line is one JSON record and one LF. A line's `prev` is `sha256:`
//! and the lowercase hex sha256 of the line before it in its stream, newline
//! excluded; `seq` runs from 0 across every segment of the stream. Each
//! segment opens with a `segment.open` line whose `prev_segment_head` is the
//! digest of the previous segment's last line.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Repo, RuntimeKind, private_file_options};
use eawf_model::keys::{Digest, ProjectCode};
use sha2::{Digest as _, Sha256};

use crate::blob;
use crate::error::{ChainDefect, StoreError};
use crate::format::{self, FormatPolicy, UpgradeApproval, UpgradeOutcome};
use crate::lock::WriterLock;
use crate::record::{Body, Kind, Payload, Record, SegmentOpen, StreamName, UtcMillis, WriterInfo};
use crate::recovery;

pub use eawf_model::format::FORMAT_WRITE;

pub use crate::recovery::replay_runs;

/// The largest `state` body kept inline, in bytes of its JSON; a larger
/// body moves to the blob store.
pub const STATE_BODY_CAP: usize = 262_144;

/// The largest `run` line, in bytes without its newline; a larger record
/// is refused.
pub const RUN_RECORD_CAP: usize = 4_096;

pub(crate) const STATE_FILE: &str = "state.jsonl";

/// The actor of the `segment.open` lines the log writes itself.
const LOG_ACTOR: &str = "hub";

/// The source of write times, so a test can cross a month boundary.
pub trait Clock {
    /// Returns the current time.
    fn now(&self) -> SystemTime;
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// A record before the log gives it `seq`, `prev`, `at` and `repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRecord {
    /// `hub`, a principal or a host harness id.
    pub actor: String,
    /// The typed payload; its kind selects the stream.
    pub body: Body,
}

/// The lines [`verify_chain`] read and found chained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainSummary {
    /// Lines of the `state` stream, headers included.
    pub state_lines: u64,
    /// Lines of every `run` segment, headers included.
    pub run_lines: u64,
}

/// The chain position after a stream's last line.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tail {
    pub(crate) next_seq: u64,
    /// The digest of the last line; `None` while the stream has none.
    pub(crate) last: Option<Digest>,
    /// The `YYYY-MM` of the `run` segment the next line extends; `None`
    /// for `state` and for a `run` stream with no line.
    pub(crate) month: Option<String>,
}

/// A segment file found in the log folder.
pub(crate) struct SegmentFile {
    pub(crate) name: String,
    /// The `YYYY-MM` a `run` file is named after.
    pub(crate) month: Option<String>,
    pub(crate) path: PathBuf,
}

/// The append side of one repository's two streams; the only writer of
/// the store while it lives, as it holds the store's writer lock.
#[derive(Debug)]
pub struct Log<C = SystemClock> {
    _lock: WriterLock,
    repo: ProjectCode,
    writer: WriterInfo,
    log_dir: PathBuf,
    blob_dir: PathBuf,
    clock: C,
    state: Tail,
    run: Tail,
    policy: FormatPolicy,
    /// The store's highest format; `None` while it carries none.
    format: Option<u32>,
    /// The `state` segments so far, which name the next one.
    state_segments: u64,
    /// The writes not synced yet; `None` between groups.
    group: Option<Group>,
    /// The failed cuts that left bytes no tail accounts for, so a later
    /// line would chain on the wrong one; every later write is refused.
    /// `None` while the files end where the tails say.
    broken: Option<Broken>,
}

/// The failed cuts of an open log. A whole line a failed cut leaves is
/// one the next open would replay, though its writer was told it failed,
/// so each cut is made again when the log is dropped, before the writer
/// lock is released.
#[derive(Debug)]
struct Broken {
    /// The first cut's failure, which every later write is refused with.
    error: StoreError,
    /// Each file whose cut failed, with the length it is cut back to.
    uncut: Vec<(PathBuf, u64)>,
}

/// The lines of one record, built by [`Log::prepare`] and not yet written.
#[derive(Debug)]
pub(crate) struct Prepared {
    stream: StreamName,
    /// The segment file the lines go to.
    pub(crate) path: PathBuf,
    /// The record's line, after a `segment.open` line when it opens one.
    text: String,
    record: Record,
    /// The stream's position after the lines.
    next: Tail,
    /// Whether the lines open a segment.
    opens: bool,
}

/// The writes since the last sync and the position both streams had
/// before them, so a failed group can be undone.
#[derive(Debug)]
struct Group {
    state: Tail,
    run: Tail,
    state_segments: u64,
    files: Vec<Touched>,
}

/// A segment file a group wrote.
#[derive(Debug)]
struct Touched {
    path: PathBuf,
    file: fs::File,
    /// The file's length when the group first wrote it, all of it synced.
    synced: u64,
}

impl Log<SystemClock> {
    /// Opens the log of `repo`, stamping records with the system clock.
    ///
    /// See [`Log::with_clock`] for the arguments and errors.
    ///
    /// # Errors
    ///
    /// As [`Log::with_clock`].
    pub fn open(
        repo: &Repo,
        project: ProjectCode,
        writer: WriterInfo,
        sink: impl FnMut(Record),
    ) -> Result<Self, StoreError> {
        Self::with_clock(repo, project, writer, SystemClock, sink)
    }
}

impl<C: Clock> Log<C> {
    /// Opens the log of `repo` under [`FormatPolicy::BUILT`].
    ///
    /// See [`Log::with_policy`] for the arguments and errors.
    ///
    /// # Errors
    ///
    /// As [`Log::with_policy`].
    pub fn with_clock(
        repo: &Repo,
        project: ProjectCode,
        writer: WriterInfo,
        clock: C,
        sink: impl FnMut(Record),
    ) -> Result<Self, StoreError> {
        Self::with_policy(repo, project, writer, clock, FormatPolicy::BUILT, sink)
    }

    /// Opens the log of `repo` as its only writer and recovers it: takes
    /// the store's exclusive writer lock without waiting, refuses a store
    /// whose highest format lies outside `policy`, checks the last
    /// line of every segment against the line before it, cutting a torn
    /// last line of a stream's newest segment and writing nothing in its
    /// place, then feeds every line of the `state` stream, headers
    /// included, to `sink` in `seq` order from 0. The lock is held until
    /// the log is dropped; its file is never removed.
    ///
    /// `project` fills every record's `repo`; `writer` fills the headers of
    /// the segments this log opens; `clock` stamps `at` and picks the
    /// month of a `run` record's segment; `policy` bounds the formats
    /// read and sets the one written. Production opens under
    /// [`FormatPolicy::BUILT`] through [`Log::open`] or [`Log::with_clock`];
    /// another policy reaches the paths where the oldest format read is
    /// below the one written.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::LockHeld`] when another open file holds the
    /// writer lock, before anything is read or written;
    /// [`StoreError::FormatNewer`] or [`StoreError::FormatOlder`] when the
    /// highest format of the segment headers, seals and configuration file
    /// is above `policy.write` or below `policy.read_min`, before anything
    /// is recovered or written; [`StoreError::Seal`] or
    /// [`StoreError::Config`] when a seal or the configuration file cannot
    /// be read for its format;
    /// [`StoreError::Chain`] when a last line is unreadable, has a `prev`
    /// other than the digest of the line before it, or is torn in a
    /// segment that is not its stream's newest, and when a `state` line
    /// breaks the `seq` order or its record shape, in which case `sink`
    /// has received the lines before it only; and [`StoreError::Io`] when
    /// a log folder or file cannot be made, read or cut.
    pub fn with_policy(
        repo: &Repo,
        project: ProjectCode,
        writer: WriterInfo,
        clock: C,
        policy: FormatPolicy,
        sink: impl FnMut(Record),
    ) -> Result<Self, StoreError> {
        let lock = WriterLock::take(repo)?;
        let log_dir = runtime_dir(repo, RuntimeKind::Log)?;
        // The format is checked before recovery, so a store this binary
        // cannot read is neither cut nor given a blob folder.
        let scan = format::scan(repo, &log_dir)?;
        format::check_readable(scan.found.as_ref(), policy, &project, &writer)?;
        let blob_dir = runtime_dir(repo, RuntimeKind::Blobs)?;
        let (state, run) = recovery::repair_ends(&log_dir)?;
        recovery::replay_state(&log_dir, sink)?;
        Ok(Self {
            _lock: lock,
            repo: project,
            writer,
            log_dir,
            blob_dir,
            clock,
            state,
            run,
            policy,
            format: scan.found.map(|found| found.format),
            state_segments: scan.state_segments,
            group: None,
            broken: None,
        })
    }

    /// Appends `record` to the stream its kind selects and syncs the file,
    /// and its folder when the file was new, writing a `segment.open` line
    /// first when the stream is empty or a `run` record falls in a later
    /// UTC month than the open segment. A `state` body over
    /// [`STATE_BODY_CAP`] is stored as a blob and the line cites it.
    ///
    /// Returns the record as written, with its `seq`, `prev`, `at` and
    /// payload.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ReservedKind`] for a `segment.open` body,
    /// [`StoreError::UpgradeRequired`] while the store's format is older
    /// than the one written, before anything is written,
    /// [`StoreError::RecordTooLarge`] for a `run` line over
    /// [`RUN_RECORD_CAP`], [`StoreError::Clock`] when the clock reads a
    /// time out of range, [`StoreError::Encode`] when the record cannot be
    /// encoded, and [`StoreError::Io`] when a file cannot be written or
    /// synced, or naming the file when an earlier failed write could not
    /// be cut back. On every error the stream is left as it was, unless
    /// the cut of this write fails too: then every later write is refused.
    pub fn append(&mut self, record: NewRecord) -> Result<Record, StoreError> {
        let prepared = self.prepare(record)?;
        let written = self
            .write(prepared)
            .and_then(|record| self.sync(|_| Ok(())).map(|()| record));
        if written.is_err() {
            self.rollback();
        }
        written
    }

    /// Builds the line of `record` in the stream its kind selects, chained
    /// after every line written so far, synced or not: a `segment.open`
    /// line comes first when the stream is empty or a `run` record falls
    /// in a later UTC month than the open segment. A `state` body over
    /// [`STATE_BODY_CAP`] is stored as a blob and the line cites it.
    /// Nothing is written to a segment file.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ReservedKind`] for a `segment.open` body,
    /// [`StoreError::UpgradeRequired`] while the store's format is older
    /// than the one written, [`StoreError::RecordTooLarge`] for a `run`
    /// line over [`RUN_RECORD_CAP`], [`StoreError::Clock`] when the clock
    /// reads a time out of range, [`StoreError::Encode`] when the record
    /// cannot be encoded, and [`StoreError::Io`] when its blob cannot be
    /// written, or naming the file when an earlier failed write could not
    /// be cut back, before anything else.
    pub(crate) fn prepare(&self, record: NewRecord) -> Result<Prepared, StoreError> {
        if let Some(broken) = &self.broken {
            return Err(broken.error.clone());
        }
        let kind = record.body.kind();
        let stream = kind.stream().ok_or(StoreError::ReservedKind { kind })?;
        if let Some(found) = self.format.filter(|found| *found < self.policy.write) {
            return Err(StoreError::UpgradeRequired {
                project: self.repo.clone(),
                found,
            });
        }
        let at = utc_millis(self.clock.now())?;
        let month = at.as_str()[..7].to_owned();
        let payload = match stream {
            StreamName::State => self.state_payload(record.body)?,
            StreamName::Run => Payload::Inline(record.body),
        };
        let tail = match stream {
            StreamName::State => &self.state,
            StreamName::Run => &self.run,
        };
        let (file, segment) = match stream {
            StreamName::State => (
                STATE_FILE.to_owned(),
                tail.last
                    .is_none()
                    .then(|| (self.state_segments + 1).to_string()),
            ),
            // A clock that steps back keeps writing the open month, so the
            // files stay in chain order by name.
            StreamName::Run => match tail.month.as_ref().filter(|open| **open >= month) {
                Some(open) => (run_file_name(open), None),
                None => (run_file_name(&month), Some(month.clone())),
            },
        };
        let mut next = tail.clone();
        let mut text = String::new();
        let opens = segment.is_some();
        if let Some(segment) = segment {
            self.push_header(&mut next, &mut text, stream, segment, &at)?;
            if stream == StreamName::Run {
                next.month = Some(month);
            }
        }
        let written = Record {
            seq: next.next_seq,
            prev: next.last.clone(),
            at,
            actor: record.actor,
            repo: self.repo.clone(),
            payload,
        };
        let line = written.to_line()?;
        if stream == StreamName::Run && line.len() > RUN_RECORD_CAP {
            return Err(StoreError::RecordTooLarge {
                kind,
                bytes: line.len(),
                cap: RUN_RECORD_CAP,
            });
        }
        push_line(&mut next, &mut text, &line, kind)?;
        Ok(Prepared {
            stream,
            path: self.log_dir.join(file),
            text,
            record: written,
            next,
            opens,
        })
    }

    /// Writes the lines of `prepared` to their segment file without a
    /// sync, as part of the open group, opening one when none is open, and
    /// moves the stream past them. `prepared` must come from
    /// [`Log::prepare`] after the last write, so its lines chain on.
    ///
    /// Returns the record as written.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the file cannot be opened or
    /// written; the group must then be undone by [`Log::rollback`].
    pub(crate) fn write(&mut self, prepared: Prepared) -> Result<Record, StoreError> {
        let group = self.group.get_or_insert_with(|| Group {
            state: self.state.clone(),
            run: self.run.clone(),
            state_segments: self.state_segments,
            files: Vec::new(),
        });
        let io = |e: std::io::Error| StoreError::io(&prepared.path, &e);
        let index = match group
            .files
            .iter()
            .position(|touched| touched.path == prepared.path)
        {
            Some(index) => index,
            None => {
                let file = private_file_options()
                    .create(true)
                    .append(true)
                    .open(&prepared.path)
                    .map_err(io)?;
                let synced = file.metadata().map_err(io)?.len();
                group.files.push(Touched {
                    path: prepared.path.clone(),
                    file,
                    synced,
                });
                group.files.len() - 1
            }
        };
        group.files[index]
            .file
            .write_all(prepared.text.as_bytes())
            .map_err(io)?;
        match prepared.stream {
            StreamName::State => {
                self.state = prepared.next;
                self.state_segments += u64::from(prepared.opens);
            }
            StreamName::Run => self.run = prepared.next,
        }
        Ok(prepared.record)
    }

    /// Syncs every file the open group wrote, once each, calling `synced`
    /// with each file's path after its sync, then syncs the log folder
    /// when the group wrote the first bytes of a file, and closes the
    /// group. Does nothing while no group is open.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] naming the file when its sync or
    /// `synced` fails, or the folder when its sync fails; the group stays
    /// open, to be undone by [`Log::rollback`].
    pub(crate) fn sync(
        &mut self,
        mut synced: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<(), StoreError> {
        let Some(group) = &self.group else {
            return Ok(());
        };
        for touched in &group.files {
            touched
                .file
                .sync_data()
                .and_then(|()| synced(&touched.path))
                .map_err(|e| StoreError::io(&touched.path, &e))?;
        }
        if group.files.iter().any(|touched| touched.synced == 0) {
            sync_folder(&self.log_dir).map_err(|e| StoreError::io(&self.log_dir, &e))?;
        }
        self.group = None;
        Ok(())
    }

    /// Undoes the open group: cuts every file it wrote back to its synced
    /// length and moves both streams back to where the group found them.
    /// When a cut fails, every later write is refused with its failure,
    /// as the file may hold lines past its stream's tail, and the cut is
    /// made again when the log is dropped. Does nothing while no group is
    /// open.
    pub(crate) fn rollback(&mut self) {
        let Some(group) = self.group.take() else {
            return;
        };
        for touched in &group.files {
            // The failure that called for the rollback is the one its
            // caller reports; a failed cut surfaces on the next write.
            self.cut_back(&touched.path, touched.synced);
        }
        self.state = group.state;
        self.run = group.run;
        self.state_segments = group.state_segments;
    }

    /// Returns the repository whose log this is.
    pub(crate) const fn project(&self) -> &ProjectCode {
        &self.repo
    }

    /// Returns the folder of the segment files.
    pub(crate) fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Raises the store to the format this log writes, once the operator
    /// has approved it: appends one `segment.open` line of the new format
    /// to `state.jsonl` and to the current month's `run` file, opening
    /// that file when the month has none, and syncs both. Older lines stay
    /// as written. Afterwards [`Log::append`] writes again.
    ///
    /// `approval` is the sealed answer to the store upgrade question; it
    /// is not needed for a store already at the written format.
    ///
    /// Returns [`UpgradeOutcome::Current`] without writing anything when
    /// the store is at the written format or carries none, and
    /// [`UpgradeOutcome::Upgraded`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] naming the file when an earlier failed
    /// write could not be cut back, before anything else;
    /// [`StoreError::UpgradeUnapproved`] when an upgrade is due
    /// and `approval` is `None`, before anything is written;
    /// [`StoreError::Clock`] when the clock reads a time out of range;
    /// [`StoreError::Encode`] when a header cannot be encoded; and
    /// [`StoreError::Io`] when a file cannot be written or synced; the
    /// `state` header is written first, so a failed `run` write leaves the
    /// store at the new format with the `run` segment still open in the
    /// old one. A failed write whose cut fails too refuses every later
    /// write.
    pub fn upgrade(
        &mut self,
        approval: Option<&UpgradeApproval>,
    ) -> Result<UpgradeOutcome, StoreError> {
        if let Some(broken) = &self.broken {
            return Err(broken.error.clone());
        }
        let to = self.policy.write;
        let Some(from) = self.format.filter(|found| *found < to) else {
            return Ok(UpgradeOutcome::Current {
                project: self.repo.clone(),
                format: self.format.unwrap_or(to),
            });
        };
        if approval.is_none() {
            return Err(StoreError::UpgradeUnapproved {
                project: self.repo.clone(),
                found: from,
                write: to,
            });
        }
        let at = utc_millis(self.clock.now())?;
        let month = at.as_str()[..7].to_owned();
        let mut state = self.state.clone();
        let mut state_text = String::new();
        let segment = (self.state_segments + 1).to_string();
        self.push_header(&mut state, &mut state_text, StreamName::State, segment, &at)?;
        // As in append, a clock that steps back keeps the open month.
        let open = self
            .run
            .month
            .clone()
            .filter(|open| *open >= month)
            .unwrap_or(month);
        let mut run = self.run.clone();
        let mut run_text = String::new();
        self.push_header(&mut run, &mut run_text, StreamName::Run, open.clone(), &at)?;
        run.month = Some(open.clone());
        self.append_synced(&self.log_dir.join(STATE_FILE), state_text.as_bytes())?;
        self.state = state;
        self.state_segments += 1;
        self.format = Some(to);
        self.append_synced(
            &self.log_dir.join(run_file_name(&open)),
            run_text.as_bytes(),
        )?;
        self.run = run;
        Ok(UpgradeOutcome::Upgraded {
            project: self.repo.clone(),
            from,
            to,
        })
    }

    /// Appends `bytes` to the file at `path`, creating it private, and
    /// syncs it. A failed write is cut back to the file's old length, so
    /// no torn line is left for the next append to extend; when the cut
    /// fails too, every later write is refused with its failure and the
    /// cut is made again when the log is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] naming `path` when the file cannot be
    /// opened, written or synced.
    fn append_synced(&mut self, path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
        let io = |e: std::io::Error| StoreError::io(path, &e);
        let mut file = private_file_options()
            .create(true)
            .append(true)
            .open(path)
            .map_err(io)?;
        let before = file.metadata().map_err(io)?.len();
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_data()) {
            // The write's own error is the one to report.
            self.cut_back(path, before);
            return Err(io(error));
        }
        Ok(())
    }

    /// Cuts the file at `path` back to `keep` bytes. When the cut fails,
    /// every later write is refused with its failure and the cut is kept
    /// for the drop to make again.
    fn cut_back(&mut self, path: &Path, keep: u64) {
        if let Err(error) = recovery::cut(path, keep) {
            self.broken
                .get_or_insert_with(|| Broken {
                    error: StoreError::io(path, &error),
                    uncut: Vec::new(),
                })
                .uncut
                .push((path.to_path_buf(), keep));
        }
    }

    /// Adds the `segment.open` line of `segment` in `stream`, written in
    /// this log's format at `at`, to `text` and moves `tail` past it.
    fn push_header(
        &self,
        tail: &mut Tail,
        text: &mut String,
        stream: StreamName,
        segment: String,
        at: &UtcMillis,
    ) -> Result<(), StoreError> {
        let header = Record {
            seq: tail.next_seq,
            prev: tail.last.clone(),
            at: at.clone(),
            actor: LOG_ACTOR.to_owned(),
            repo: self.repo.clone(),
            payload: Payload::Inline(Body::SegmentOpen(SegmentOpen {
                stream,
                segment,
                prev_segment_head: tail.last.clone(),
                format: self.policy.write,
                writer: self.writer.clone(),
            })),
        };
        push_line(tail, text, &header.to_line()?, Kind::SegmentOpen)
    }

    /// Returns `body` inline, or moved to the blob store when its JSON is
    /// over [`STATE_BODY_CAP`].
    fn state_payload(&self, body: Body) -> Result<Payload, StoreError> {
        let kind = body.kind();
        let bytes = serde_json::to_vec(&body).map_err(|e| StoreError::Encode {
            kind: kind.as_str(),
            reason: e.to_string(),
        })?;
        if bytes.len() <= STATE_BODY_CAP {
            return Ok(Payload::Inline(body));
        }
        let blob = blob::write(&self.blob_dir, kind, &bytes)?;
        Ok(Payload::Blob { kind, blob })
    }
}

impl<C> Drop for Log<C> {
    /// Makes every cut that failed while the log was open again, before the
    /// writer lock is released, so the next open replays no line of a
    /// failed write. A cut that fails again is left as it is: a drop has
    /// no caller to report it to.
    fn drop(&mut self) {
        let Some(broken) = self.broken.take() else {
            return;
        };
        for (path, keep) in &broken.uncut {
            let _ = recovery::cut(path, *keep);
        }
    }
}

/// Reads every line of every segment of both streams and checks the chain:
/// each segment opens with a `segment.open` of its stream whose
/// `prev_segment_head` is the digest of the line before it, `seq` runs
/// from 0 without gaps, every `prev` is the digest of the line before it,
/// and every line has its newline and its closed record shape. An absent
/// stream passes with no lines. The last line of a stream's newest
/// segment may lack its newline while a write is in flight; it is skipped
/// and nothing is written.
///
/// Returns the count of whole lines read per stream.
///
/// # Errors
///
/// Returns [`StoreError::Chain`] naming the file, segment and `seq` of the
/// first line that breaks the chain, and [`StoreError::Io`] when the log
/// folder or a segment file cannot be read.
pub fn verify_chain(repo: &Repo) -> Result<ChainSummary, StoreError> {
    let log_dir = runtime_dir(repo, RuntimeKind::Log)?;
    let state_path = log_dir.join(STATE_FILE);
    let state_files: Vec<SegmentFile> = if state_path.exists() {
        vec![SegmentFile {
            name: STATE_FILE.to_owned(),
            month: None,
            path: state_path,
        }]
    } else {
        Vec::new()
    };
    Ok(ChainSummary {
        state_lines: verify_stream(StreamName::State, &state_files)?,
        run_lines: verify_stream(StreamName::Run, &run_files(&log_dir)?)?,
    })
}

/// Checks the chain of one stream across `files`, oldest first, and
/// returns its line count.
fn verify_stream(stream: StreamName, files: &[SegmentFile]) -> Result<u64, StoreError> {
    let mut expected = 0_u64;
    let mut last: Option<String> = None;
    for (position, file) in files.iter().enumerate() {
        let mut bytes = fs::read(&file.path).map_err(|e| StoreError::io(&file.path, &e))?;
        // Only the newest segment takes writes, so only its last line can
        // be one still being written; elsewhere a missing LF is a defect.
        if position + 1 == files.len() {
            bytes.truncate(
                bytes
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |end| end + 1),
            );
        }
        let mut segment: Option<String> = None;
        for (index, piece) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
            let fail = |segment: &Option<String>, seq: u64, defect| StoreError::Chain {
                file: file.name.clone(),
                segment: segment.clone(),
                seq: Some(seq),
                defect,
            };
            let raw = piece
                .strip_suffix(b"\n")
                .ok_or_else(|| fail(&segment, expected, ChainDefect::Unterminated))?;
            let record = std::str::from_utf8(raw)
                .map_err(|e| e.to_string())
                .and_then(|line| Record::parse_line(line).map_err(|e| e.to_string()))
                .map_err(|reason| fail(&segment, expected, ChainDefect::Unreadable(reason)))?;
            let kind = record.payload.kind();
            if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
                segment = Some(open.segment.clone());
                if open.stream != stream {
                    return Err(fail(&segment, record.seq, ChainDefect::WrongStream(kind)));
                }
                if file
                    .month
                    .as_ref()
                    .is_some_and(|month| *month != open.segment)
                {
                    let found = open.segment.clone();
                    return Err(fail(
                        &segment,
                        record.seq,
                        ChainDefect::SegmentName { found },
                    ));
                }
                if open.prev_segment_head.as_ref().map(Digest::as_str) != last.as_deref() {
                    return Err(fail(&segment, record.seq, ChainDefect::SegmentHead));
                }
            } else if index == 0 {
                return Err(fail(&segment, record.seq, ChainDefect::NoSegmentOpen));
            } else if kind.stream() != Some(stream) {
                return Err(fail(&segment, record.seq, ChainDefect::WrongStream(kind)));
            }
            if record.seq != expected {
                return Err(fail(&segment, record.seq, ChainDefect::SeqGap { expected }));
            }
            if record.prev.as_ref().map(Digest::as_str) != last.as_deref() {
                return Err(fail(&segment, record.seq, ChainDefect::Prev));
            }
            last = Some(format!("sha256:{}", sha256_hex(raw)));
            expected += 1;
        }
    }
    Ok(expected)
}

/// Returns the lowercase hex sha256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn runtime_dir(repo: &Repo, kind: RuntimeKind) -> Result<PathBuf, StoreError> {
    repo.runtime(kind)
        .map_err(|e| StoreError::io(&repo.main_root, &e))
}

fn run_file_name(month: &str) -> String {
    format!("run-{month}.jsonl")
}

/// Lists the `run-YYYY-MM.jsonl` files of `log_dir`, oldest month first.
pub(crate) fn run_files(log_dir: &Path) -> Result<Vec<SegmentFile>, StoreError> {
    let entries = fs::read_dir(log_dir).map_err(|e| StoreError::io(log_dir, &e))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| StoreError::io(log_dir, &e))?;
        let name = entry.file_name();
        let Some(month) = name
            .to_str()
            .and_then(|name| name.strip_prefix("run-"))
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .filter(|month| is_month(month))
        else {
            continue;
        };
        files.push(SegmentFile {
            name: run_file_name(month),
            month: Some(month.to_owned()),
            path: entry.path(),
        });
    }
    files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

/// Accepts `YYYY-MM` with a month from 01 to 12.
fn is_month(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[..4].iter().chain(&bytes[5..]).all(u8::is_ascii_digit)
        && (b"01".as_slice()..=b"12".as_slice()).contains(&&bytes[5..])
}

/// Adds `line` and its newline to `text` and moves `tail` past it.
fn push_line(tail: &mut Tail, text: &mut String, line: &str, kind: Kind) -> Result<(), StoreError> {
    tail.last = Some(line_digest(line, kind)?);
    tail.next_seq += 1;
    text.push_str(line);
    text.push('\n');
    Ok(())
}

pub(crate) fn line_digest(line: &str, kind: Kind) -> Result<Digest, StoreError> {
    Digest::try_from(format!("sha256:{}", sha256_hex(line.as_bytes()))).map_err(|e| {
        StoreError::Encode {
            kind: kind.as_str(),
            reason: e.to_string(),
        }
    })
}

/// Syncs the folder `dir`, so the entry of a file created in it lasts.
#[cfg(unix)]
fn sync_folder(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Does nothing: std cannot open a folder for a sync on this platform.
#[cfg(not(unix))]
fn sync_folder(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Formats `time` as an RFC 3339 UTC time with milliseconds.
fn utc_millis(time: SystemTime) -> Result<UtcMillis, StoreError> {
    let clock = |reason: String| StoreError::Clock { reason };
    let since = time
        .duration_since(UNIX_EPOCH)
        .map_err(|e| clock(e.to_string()))?;
    let seconds = since.as_secs();
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let of_day = seconds % 86_400;
    let text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
        since.subsec_millis(),
    );
    // A year past 9999 gives five digits, which the form refuses.
    UtcMillis::try_from(text).map_err(|e| clock(e.to_string()))
}

/// Returns the proleptic Gregorian `(year, month, day)` of `days` after
/// 1970-01-01, by the era arithmetic of Howard Hinnant's `civil_from_days`.
const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Shift the epoch to 0000-03-01, so a leap day ends its 400-year era.
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_layout::{Class, Instance};
    use eawf_model::keys::RunKey;
    use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};

    use super::*;
    use crate::record::{RunStatusSet, TaskStatusSet};
    use crate::recovery::CUT_SYNCS;

    fn task(number: u32, actor: &str) -> Result<NewRecord, Box<dyn Error>> {
        Ok(NewRecord {
            actor: actor.to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: format!("ABC-{number:04}").parse()?,
                status: TaskStatus::Planned,
                request: None,
            }),
        })
    }

    #[test]
    fn cut_syncs_each_file_a_rolled_back_group_wrote() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        let writer = WriterInfo {
            version: "0.1.0-dev.1".parse()?,
            instance: Instance::parse("default")?,
        };
        let mut log = Log::open(&repo, "ABC".parse()?, writer, |_| ())?;
        log.append(task(1, "durable")?)?;
        let state = log.prepare(task(2, "doomed")?)?;
        let state_path = state.path.clone();
        log.write(state)?;
        let run = log.prepare(NewRecord {
            actor: "doomed".to_owned(),
            body: Body::RunStatus(RunStatusSet {
                run: "RUN-00000001".parse::<RunKey>()?,
                status: RunStatus::ALL[0],
                request: None,
            }),
        })?;
        let run_path = run.path.clone();
        log.write(run)?;

        let before = CUT_SYNCS.with(std::cell::Cell::get);
        log.rollback();
        assert_eq!(CUT_SYNCS.with(std::cell::Cell::get), before + 2);
        assert!(!fs::read_to_string(&state_path)?.contains("doomed"));
        assert_eq!(fs::read(&run_path)?, b"");
        Ok(())
    }

    #[test]
    fn rollback_that_cannot_cut_a_file_refuses_every_later_write() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        let writer = WriterInfo {
            version: "0.1.0-dev.1".parse()?,
            instance: Instance::parse("default")?,
        };
        let mut log = Log::open(&repo, "ABC".parse()?, writer, |_| ())?;
        log.append(task(1, "durable")?)?;
        let prepared = log.prepare(task(2, "doomed")?)?;
        let path = prepared.path.clone();
        log.write(prepared)?;
        // A folder in the file's place opens for writing on no platform,
        // so the cut fails; the file comes back with the doomed line.
        let moved = path.with_extension("moved");
        fs::rename(&path, &moved)?;
        fs::create_dir(&path)?;
        log.rollback();
        fs::remove_dir(&path)?;
        fs::rename(&moved, &path)?;

        let refused = log.append(task(3, "after")?);
        assert!(
            matches!(&refused, Err(StoreError::Io { path: failed, .. }) if *failed == path),
            "{refused:?}"
        );
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("doomed"));
        assert!(!text.contains("after"));
        Ok(())
    }
}
