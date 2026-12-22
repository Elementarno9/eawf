//! Store recovery on open: the last-line check of every segment with the
//! cut of a torn last line, and the ordered replay of the `state` stream.
//!
//! A torn line is one that is not a whole JSON document ending in LF. Only
//! a stream's newest segment takes writes, and a line is acknowledged only
//! after its write is synced, so a torn last line there was never
//! acknowledged: it is cut and nothing is written in its place.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use eawf_model::keys::Digest;
use serde::de::IgnoredAny;

use crate::error::{ChainDefect, StoreError};
use crate::log::{STATE_FILE, SegmentFile, Tail, line_digest, run_files, sha256_hex};
use crate::record::{Body, Payload, Record};

/// Bytes read from a file's end per step while looking for its last
/// lines; one step holds most `run` lines whole.
const TAIL_STEP: u64 = 8_192;

/// Whole lines a tail read holds at least: a last line that may be torn,
/// the line checked after a cut, and the line its `prev` names.
const TAIL_LINES: usize = 3;

/// Checks the last line of every segment of both streams against the line
/// before it, cutting a torn last line of a stream's newest segment, and
/// returns where the `state` and the `run` stream go on.
///
/// # Errors
///
/// Returns [`StoreError::Chain`] when a last line is unreadable, has a
/// `prev` other than the digest of the line before it, or is torn in a
/// segment that is not its stream's newest, and [`StoreError::Io`] when a
/// segment file cannot be listed, read or cut.
pub(crate) fn repair_ends(log_dir: &Path) -> Result<(Tail, Tail), StoreError> {
    let state_file = SegmentFile {
        name: STATE_FILE.to_owned(),
        month: None,
        path: log_dir.join(STATE_FILE),
    };
    let state = check_end(&state_file, None, true)?.unwrap_or_default();
    let files = run_files(log_dir)?;
    let mut run = Tail::default();
    for (index, file) in files.iter().enumerate() {
        let before = run.last.as_ref().map(Digest::as_str);
        if let Some(end) = check_end(file, before, index + 1 == files.len())? {
            run = end;
        }
    }
    Ok((state, run))
}

/// Feeds every whole line of `state.jsonl` to `sink` in file order,
/// refusing the first line whose `seq` is not one above the line before
/// it, counting from 0. Nothing past a refused line reaches `sink`. An
/// absent stream feeds nothing. A last line without its LF is skipped and
/// the file is left as it is: a reader meets it while a write is in
/// flight, and only the writer's [`repair_ends`] cuts it.
///
/// # Errors
///
/// Returns [`StoreError::Chain`] with [`ChainDefect::SeqGap`] for a gap or
/// a repeat and [`ChainDefect::Unreadable`] for a line that fails its
/// record shape, each naming the line's segment and `seq`, and
/// [`StoreError::Io`] when the file cannot be read.
pub(crate) fn replay_state(log_dir: &Path, mut sink: impl FnMut(Record)) -> Result<(), StoreError> {
    let path = log_dir.join(STATE_FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::io(&path, &e)),
    };
    // One line is held at a time, so a reader's heap does not grow with
    // the stream.
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut segment: Option<String> = None;
    for expected in 0_u64.. {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(|e| StoreError::io(&path, &e))?;
        // The end of the file, or a last line still without its LF.
        let Some(raw) = line.strip_suffix(b"\n") else {
            break;
        };
        let fail = |segment: &Option<String>, seq: u64, defect| StoreError::Chain {
            file: STATE_FILE.to_owned(),
            segment: segment.clone(),
            seq: Some(seq),
            defect,
        };
        let (_, record) = parse(raw).map_err(|defect| fail(&segment, expected, defect))?;
        if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
            segment = Some(open.segment.clone());
        }
        if record.seq != expected {
            return Err(fail(&segment, record.seq, ChainDefect::SeqGap { expected }));
        }
        sink(record);
    }
    Ok(())
}

/// Feeds every whole line of the `run` stream to `sink`: each
/// `run-YYYY-MM.jsonl` segment of `log_dir` oldest month first, each in
/// file order, refusing the first line whose `seq` is not one above the
/// line before it in the stream, counting from 0 across segments. Nothing
/// past a refused line reaches `sink`. A stream with no segment feeds
/// nothing. A segment's last line without its LF is skipped and the file
/// is left as it is, as [`replay_state`] does. Every segment is read in
/// full; only the chain link of each segment's last line is checked, by
/// [`repair_ends`] when the writer opens the log.
///
/// # Errors
///
/// Returns [`StoreError::Chain`] with [`ChainDefect::SeqGap`] for a gap or
/// a repeat and [`ChainDefect::Unreadable`] for a line that fails its
/// record shape, each naming the line's file, segment and `seq`, and
/// [`StoreError::Io`] when the folder or a segment cannot be read.
pub fn replay_runs(log_dir: &Path, mut sink: impl FnMut(Record)) -> Result<(), StoreError> {
    if !log_dir.is_dir() {
        return Ok(());
    }
    let mut expected = 0_u64;
    for file in run_files(log_dir)? {
        let bytes = fs::read(&file.path).map_err(|e| StoreError::io(&file.path, &e))?;
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            continue;
        };
        let mut segment: Option<String> = None;
        for raw in bytes[..end].split(|byte| *byte == b'\n') {
            let fail = |segment: &Option<String>, seq: u64, defect| StoreError::Chain {
                file: file.name.clone(),
                segment: segment.clone(),
                seq: Some(seq),
                defect,
            };
            let (_, record) = parse(raw).map_err(|defect| fail(&segment, expected, defect))?;
            if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
                segment = Some(open.segment.clone());
            }
            if record.seq != expected {
                return Err(fail(&segment, record.seq, ChainDefect::SeqGap { expected }));
            }
            expected += 1;
            sink(record);
        }
    }
    Ok(())
}

/// Checks the last line of the segment `file` against the line before it
/// and returns the chain position after it, or `None` for an absent or
/// empty file. `before` is the digest of the previous segment's last line,
/// the line before a segment's first. In the stream's `newest` segment a
/// torn last line is cut first; the line before it is then the last.
fn check_end(
    file: &SegmentFile,
    before: Option<&str>,
    newest: bool,
) -> Result<Option<Tail>, StoreError> {
    let path = &file.path;
    let io = |e: io::Error| StoreError::io(path, &e);
    let mut handle = match File::open(path) {
        Ok(handle) => handle,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let len = handle.metadata().map_err(io)?.len();
    let window = tail_window(&mut handle, len).map_err(io)?;
    let mut lines: Vec<&[u8]> = window.split_inclusive(|byte| *byte == b'\n').collect();
    let Some(&last) = lines.last() else {
        return Ok(None);
    };
    let chain = |seq, defect| StoreError::Chain {
        file: file.name.clone(),
        segment: last_segment(path),
        seq,
        defect,
    };
    let torn = match last.strip_suffix(b"\n") {
        None => Some(ChainDefect::Unterminated),
        Some(raw) => serde_json::from_slice::<IgnoredAny>(raw)
            .err()
            .map(|e| ChainDefect::Unreadable(e.to_string())),
    };
    if let Some(defect) = torn {
        if !newest {
            return Err(chain(None, defect));
        }
        lines.pop();
        cut(path, len - last.len() as u64).map_err(|e| StoreError::io(path, &e))?;
    }
    let Some(last) = lines.pop() else {
        return Ok(None);
    };
    // Every line but a window's last ends in LF.
    let raw = &last[..last.len() - 1];
    let (text, record) = parse(raw).map_err(|defect| chain(None, defect))?;
    let expected = match lines.last() {
        Some(line) => Some(format!("sha256:{}", sha256_hex(&line[..line.len() - 1]))),
        None => before.map(str::to_owned),
    };
    if record.prev.as_ref().map(Digest::as_str) != expected.as_deref() {
        return Err(chain(Some(record.seq), ChainDefect::Prev));
    }
    let next_seq = record.seq.checked_add(1).ok_or_else(|| {
        chain(
            Some(record.seq),
            ChainDefect::Unreadable("seq is at its maximum".to_owned()),
        )
    })?;
    Ok(Some(Tail {
        next_seq,
        last: Some(line_digest(text, record.payload.kind())?),
        month: file.month.clone(),
    }))
}

/// Reads the end of a file of `len` bytes, starting at a line boundary and
/// holding at least [`TAIL_LINES`] whole lines or the whole file. Reads
/// backwards in growing steps, so a long log costs a few lines.
pub(crate) fn tail_window(file: &mut File, len: u64) -> io::Result<Vec<u8>> {
    let mut step = TAIL_STEP;
    loop {
        let start = len.saturating_sub(step);
        file.seek(SeekFrom::Start(start))?;
        let mut window = Vec::new();
        (&*file).take(len - start).read_to_end(&mut window)?;
        if start == 0 {
            return Ok(window);
        }
        let mut newlines = window
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n');
        if let Some((first, _)) = newlines.next()
            && newlines.count() >= TAIL_LINES
        {
            // The bytes up to the first LF may be the end of a longer line.
            window.drain(..=first);
            return Ok(window);
        }
        step = step.saturating_mul(4);
    }
}

/// Cuts the file at `path` to `keep` bytes and syncs it, through a handle
/// of its own: on Windows an append-only handle lacks the write access a
/// cut needs.
///
/// # Errors
///
/// Returns the [`io::Error`] of a file that cannot be opened for writing,
/// cut or synced.
pub(crate) fn cut(path: &Path, keep: u64) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    #[cfg(test)]
    let file = CountedSyncs(file);
    file.set_len(keep)?;
    file.sync_data()
}

#[cfg(test)]
thread_local! {
    /// The syncs [`cut`] has made on this thread, which a test reads to
    /// see that every cut is synced.
    pub(crate) static CUT_SYNCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The handle a test build cuts through: it counts each sync of its file
/// in `CUT_SYNCS`, so a cut that leaves out its sync counts none.
#[cfg(test)]
struct CountedSyncs(File);

#[cfg(test)]
impl CountedSyncs {
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()?;
        CUT_SYNCS.with(|syncs| syncs.set(syncs.get() + 1));
        Ok(())
    }
}

/// Parses one line, its newline removed, and returns it as text with its
/// record.
fn parse(raw: &[u8]) -> Result<(&str, Record), ChainDefect> {
    let text = std::str::from_utf8(raw).map_err(|e| ChainDefect::Unreadable(e.to_string()))?;
    let record = Record::parse_line(text).map_err(|e| ChainDefect::Unreadable(e.to_string()))?;
    Ok((text, record))
}

/// Returns the segment the last line of the file at `path` lies in: the
/// one its last readable `segment.open` names. Reads the whole file, which
/// only a refusal pays for; an unreadable file names no segment.
fn last_segment(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()?
        .split(|byte| *byte == b'\n')
        .rev()
        .find_map(|raw| match parse(raw).ok()?.1.payload {
            Payload::Inline(Body::SegmentOpen(open)) => Some(open.segment),
            Payload::Inline(_) | Payload::Blob { .. } => None,
        })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::Write as _;

    use eawf_layout::{Class, Instance, Repo, RuntimeKind};
    use eawf_model::keys::RunKey;
    use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};

    use super::*;
    use crate::log::{Log, NewRecord};
    use crate::record::{RunStatusSet, TaskStatusSet, WriterInfo};

    #[test]
    fn cut_syncs_once_per_torn_segment_repaired_on_open() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        let writer = WriterInfo {
            version: "0.1.0-dev.1".parse()?,
            instance: Instance::parse("default")?,
        };
        let mut log = Log::open(&repo, "ABC".parse()?, writer.clone(), |_| ())?;
        let state = log.append(NewRecord {
            actor: "hub".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: "ABC-0001".parse()?,
                status: TaskStatus::Planned,
                request: None,
            }),
        })?;
        let run = log.append(NewRecord {
            actor: "hub".to_owned(),
            body: Body::RunStatus(RunStatusSet {
                run: "RUN-00000001".parse::<RunKey>()?,
                status: RunStatus::ALL[0],
                request: None,
            }),
        })?;
        drop(log);
        let log_dir = repo.runtime(RuntimeKind::Log)?;
        let state_path = log_dir.join(STATE_FILE);
        let run_path = run_files(&log_dir)?.pop().ok_or("a run file")?.path;
        for path in [&state_path, &run_path] {
            let mut file = OpenOptions::new().append(true).open(path)?;
            file.write_all(b"{\"seq\": ")?;
        }

        let before = CUT_SYNCS.with(std::cell::Cell::get);
        let mut replayed = Vec::new();
        let _log = Log::open(&repo, "ABC".parse()?, writer, |record| {
            replayed.push(record)
        })?;
        assert_eq!(CUT_SYNCS.with(std::cell::Cell::get), before + 2);
        assert_eq!(replayed.last(), Some(&state));
        assert!(fs::read_to_string(&state_path)?.ends_with('\n'));
        assert!(fs::read_to_string(&run_path)?.ends_with(&format!("{}\n", run.to_line()?)));
        Ok(())
    }
}
