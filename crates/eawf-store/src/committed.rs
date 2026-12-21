//! The committed tier and the guard in front of it: the configuration and
//! rule files, the seals and the Decision file, written only behind a
//! [`CommittedWriter`] token, and the readers of the committed files and
//! the local `state` stream.
//!
//! Seals and whole files are written by temporary file and rename, so a
//! reader or a crash never sees half a file; the Decision file is only
//! appended to, so a line once written is never rewritten.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use eawf_layout::{CommittedWriter, PathClass, Repo, RuntimeKind, Verb, classify};
use eawf_model::decision::{DecisionRow, RowOrigin};
use eawf_model::keys::MilestoneKey;
use eawf_model::seal::Seal;
use serde::de::IgnoredAny;

use crate::error::StoreError;
use crate::record::Record;
use crate::recovery::{cut, replay_state, tail_window};

/// Why the guard refused a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommittedRefusal {
    /// The path is committed and the caller holds no committed-writer
    /// token.
    NoToken,
    /// The path is a seal or the Decision file, which only
    /// [`write_seal`] and [`append_decisions`] write, so their write-once
    /// and append-only rules cannot be bypassed.
    OwnWriter,
    /// The seal exists; a seal is never rewritten.
    SealExists,
    /// The token's verb is not one that writes this file: only `ship open`
    /// and `import` write a seal.
    WrongVerb,
    /// The path names no fixed place in either tier: it is absolute, holds
    /// `..`, lies in a linked worktree, or is outside the committed files
    /// and the local folder. Such a path could reach a committed file the
    /// guard cannot see.
    Unclassified,
}

impl fmt::Display for CommittedRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoToken => "a committed path needs the committed-writer token",
            Self::OwnWriter => "a seal or the Decision file is written only by its own writer",
            Self::SealExists => "the seal exists and is never rewritten",
            Self::WrongVerb => "the token's verb does not write this file",
            Self::Unclassified => "the path is in neither the committed nor the local tier",
        })
    }
}

/// What [`read`] found in both tiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tiers {
    /// Every seal, in Milestone key order.
    pub seals: Vec<Seal>,
    /// Every Decision row, in file order.
    pub decisions: Vec<DecisionRow>,
    /// Every line of the local `state` stream, segment headers included,
    /// in `seq` order.
    pub state: Vec<Record>,
}

/// The seals and Decision rows of the committed tier, which [`replay`] and
/// [`read_committed`] return beside a `state` stream they do not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// Every seal, in Milestone key order.
    pub seals: Vec<Seal>,
    /// Every Decision row, in file order.
    pub decisions: Vec<DecisionRow>,
}

/// Writes `bytes` as the whole file at `rel`, a path relative to the main
/// checkout, by temporary file and rename, creating missing folders.
///
/// A path [`classify`] calls [`PathClass::Local`] needs no token. The
/// configuration and rule files need `token`. Every other path is refused
/// before anything is written.
///
/// # Errors
///
/// Returns [`StoreError::CommittedWriteRefused`] with
/// [`CommittedRefusal::NoToken`] for a committed path without `token`,
/// [`CommittedRefusal::OwnWriter`] for a seal or the Decision file, and
/// [`CommittedRefusal::Unclassified`] for a path in neither tier; and
/// [`StoreError::Io`] when a folder or the file cannot be written.
pub fn write_file(
    repo: &Repo,
    rel: &Path,
    bytes: &[u8],
    token: Option<&CommittedWriter>,
) -> Result<(), StoreError> {
    let path = repo.main_root.join(rel);
    let refuse = |reason| {
        Err(StoreError::CommittedWriteRefused {
            path: path.clone(),
            reason,
        })
    };
    match classify(rel) {
        PathClass::Local => {}
        PathClass::Committed if token.is_none() => return refuse(CommittedRefusal::NoToken),
        PathClass::Committed if path == repo.config() || path == repo.rules() => {}
        PathClass::Committed => return refuse(CommittedRefusal::OwnWriter),
        PathClass::Worktree | PathClass::Unknown => {
            return refuse(CommittedRefusal::Unclassified);
        }
    }
    replace_file(&path, bytes)
}

/// Writes `seal` once as `<milestone>.json` in the seal folder, in its
/// pretty form, by temporary file and rename.
///
/// The file name is the seal's own `milestone`, so the two never differ.
/// Only the token of `ship open` or `import` writes a seal.
///
/// Returns the path written.
///
/// # Errors
///
/// Returns [`StoreError::CommittedWriteRefused`] with
/// [`CommittedRefusal::WrongVerb`] when `writer` is the token of any other
/// verb and [`CommittedRefusal::SealExists`] when the file exists, writing
/// nothing in either case; [`StoreError::Refused`] when the seal fails its
/// model; and [`StoreError::Io`] when the folder or the file cannot be
/// written.
pub fn write_seal(
    repo: &Repo,
    seal: &Seal,
    writer: &CommittedWriter,
) -> Result<PathBuf, StoreError> {
    let path = repo.seal(seal.milestone.as_str());
    if !matches!(writer.verb(), Verb::ShipOpen | Verb::Import) {
        return Err(StoreError::CommittedWriteRefused {
            path,
            reason: CommittedRefusal::WrongVerb,
        });
    }
    let text = seal
        .to_pretty()
        .map_err(|e| StoreError::Refused(Box::new(e)))?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(StoreError::CommittedWriteRefused {
                path,
                reason: CommittedRefusal::SealExists,
            });
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(StoreError::io(&path, &e)),
    }
    replace_file(&path, text.as_bytes())?;
    Ok(path)
}

/// Appends `rows` to the Decision file, one line each, creating the file
/// when it is absent; an empty `rows` only creates it.
///
/// The verb of `writer` decides the rules the rows meet: `import` writes
/// [`RowOrigin::Importer`] rows, which may carry an empty ruling by a bare
/// `operator`, and every other verb writes [`RowOrigin::Hub`] rows. Every
/// row is checked before anything is written, so a refused row leaves the
/// file as it was. Existing whole lines are never rewritten: a file that
/// ends in part of a row, as a failed write whose cut failed leaves it, is
/// cut back to its last whole row first, and a whole last row without its
/// newline gets one before the new rows.
///
/// # Errors
///
/// Returns [`StoreError::Refused`] with the row's `ruling_too_long`,
/// `ruling_empty` or `schema_validation_failed` refusal, and
/// [`StoreError::Io`] when the folder or the file cannot be read, cut or
/// written; while a partial last row cannot be cut nothing is appended. A
/// failed write is cut back to the file's old length, and when that cut
/// fails too the error's reason says so, as the file may then end in a
/// partial row.
pub fn append_decisions(
    repo: &Repo,
    rows: &[DecisionRow],
    writer: &CommittedWriter,
) -> Result<(), StoreError> {
    let origin = match writer.verb() {
        Verb::Import => RowOrigin::Importer,
        Verb::Init | Verb::ConfigSet | Verb::Rules | Verb::ShipOpen => RowOrigin::Hub,
    };
    let mut text = String::new();
    for row in rows {
        text.push_str(
            &row.to_line(origin)
                .map_err(|e| StoreError::Refused(Box::new(e)))?,
        );
        text.push('\n');
    }
    let path = repo.decisions();
    let io = |e: std::io::Error| StoreError::io(&path, &e);
    create_parent(&path)?;
    let text = format!("{}{text}", ready_end(&path).map_err(io)?);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(io)?;
    let before = file.metadata().map_err(io)?.len();
    if let Err(error) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        return Err(match cut(&path, before) {
            Ok(()) => io(error),
            Err(failed) => StoreError::Io {
                reason: format!("{error}; cutting it back to {before} bytes failed: {failed}"),
                path,
            },
        });
    }
    Ok(())
}

/// Readies the end of the Decision file at `path` for an append and
/// returns what goes before the new rows: a newline after a whole last
/// row that lacks one, else nothing. A last line that is not a whole JSON
/// document is part of a row a failed cut left; it is cut, so no row is
/// appended onto it. An absent or empty file needs nothing.
///
/// # Errors
///
/// Returns the [`io::Error`] of a file that cannot be read or cut.
fn ready_end(path: &Path) -> io::Result<&'static str> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(""),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let window = tail_window(&mut file, len)?;
    let start = window
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    let last = &window[start..];
    if last.is_empty() {
        return Ok("");
    }
    if serde_json::from_slice::<IgnoredAny>(last).is_ok() {
        return Ok("\n");
    }
    cut(path, len - last.len() as u64)?;
    Ok("")
}

/// Reads every seal, every Decision row and every line of the local
/// `state` stream of `repo`, as [`replay`] does, holding every line.
///
/// # Errors
///
/// As [`replay`].
pub fn read(repo: &Repo) -> Result<Tiers, StoreError> {
    let mut state = Vec::new();
    let committed = replay(repo, |record| state.push(record))?;
    Ok(Tiers {
        seals: committed.seals,
        decisions: committed.decisions,
        state,
    })
}

/// Feeds every line of the local `state` stream of `repo`, segment
/// headers included, to `sink` in `seq` order, then reads every seal and
/// every Decision row. No line is kept once `sink` has it, so a caller
/// that projects each line holds the stream only once.
/// A missing log folder reads as an empty stream and is not created.
///
/// Decision rows are read under the importer's rules, the wider of the
/// two, as a reader cannot tell who wrote a row; the hub's stricter rules
/// apply when a row is written. Lines the writer has not finished are
/// not read.
///
/// # Errors
///
/// Returns [`StoreError::Chain`] for a `state` line that breaks the chain,
/// after `sink` has received the lines before it only;
/// [`StoreError::Seal`] for a seal that fails its model or whose
/// `milestone` differs from its file name, [`StoreError::Decision`] for a
/// Decision line that fails its model, both after `sink` has received
/// every line; and [`StoreError::Io`] when a file or folder cannot be
/// read.
pub fn replay(repo: &Repo, sink: impl FnMut(Record)) -> Result<Committed, StoreError> {
    replay_state(&repo.runtime_path(RuntimeKind::Log), sink)?;
    read_committed(repo)
}

/// Reads every seal and every Decision row of `repo`, leaving the `state`
/// stream unread, for a caller that replays the stream itself.
///
/// # Errors
///
/// Returns [`StoreError::Seal`], [`StoreError::Decision`] and
/// [`StoreError::Io`] as [`replay`] does.
pub fn read_committed(repo: &Repo) -> Result<Committed, StoreError> {
    Ok(Committed {
        seals: read_seals(repo)?,
        decisions: read_decisions(repo)?,
    })
}

/// Reads every seal in the seal folder, which also holds the Decision
/// file, in Milestone key order.
fn read_seals(repo: &Repo) -> Result<Vec<Seal>, StoreError> {
    let decisions = repo.decisions();
    let Some(folder) = decisions.parent() else {
        return Ok(Vec::new());
    };
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::io(folder, &e)),
    };
    let mut seals = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| StoreError::io(folder, &e))?.path();
        let Some(key) = seal_key(repo, &path) else {
            continue;
        };
        let text = fs::read_to_string(&path).map_err(|e| StoreError::io(&path, &e))?;
        let seal = Seal::parse(&text).map_err(|e| StoreError::Seal {
            path: path.clone(),
            reason: e.message,
        })?;
        if seal.milestone != key {
            return Err(StoreError::Seal {
                path,
                reason: format!("milestone {} differs from the file name", seal.milestone),
            });
        }
        seals.push(seal);
    }
    seals.sort_by(|a, b| a.milestone.as_str().cmp(b.milestone.as_str()));
    Ok(seals)
}

/// Returns the Milestone key `path` is the seal path of, or `None` for any
/// other file.
fn seal_key(repo: &Repo, path: &Path) -> Option<MilestoneKey> {
    if path.extension().is_none_or(|extension| extension != "json") {
        return None;
    }
    let key = path.file_stem()?.to_str()?.parse::<MilestoneKey>().ok()?;
    (repo.seal(key.as_str()) == path).then_some(key)
}

/// Reads every line of the Decision file; an absent file holds none.
fn read_decisions(repo: &Repo) -> Result<Vec<DecisionRow>, StoreError> {
    let path = repo.decisions();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::io(&path, &e)),
    };
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            DecisionRow::parse(line, RowOrigin::Importer).map_err(|error| StoreError::Decision {
                path: path.clone(),
                line: index + 1,
                error: Box::new(error),
            })
        })
        .collect()
}

/// Writes `bytes` to a temporary file beside `path`, syncs it and renames
/// it over `path`, then syncs the folder so the new entry lasts. The
/// temporary file is removed when any step fails.
fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let folder = create_parent(path)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = fs::File::create(&temporary)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&temporary, path));
    if let Err(error) = written {
        // The removal is best effort: the write's own error is the one to
        // report.
        let _ = fs::remove_file(&temporary);
        return Err(StoreError::io(path, &error));
    }
    sync_folder(&folder).map_err(|e| StoreError::io(&folder, &e))
}

/// Creates the folder of `path` and its missing parents and returns it.
fn create_parent(path: &Path) -> Result<PathBuf, StoreError> {
    let folder = path.parent().unwrap_or(path).to_path_buf();
    fs::create_dir_all(&folder).map_err(|e| StoreError::io(&folder, &e))?;
    Ok(folder)
}

/// Syncs the folder `dir`, so the entry of a file renamed into it lasts.
#[cfg(unix)]
fn sync_folder(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Does nothing: std cannot open a folder for a sync on this platform.
#[cfg(not(unix))]
fn sync_folder(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_layout::{Class, Instance};
    use eawf_model::status::TaskStatus;

    use super::*;
    use crate::error::ChainDefect;
    use crate::log::{Log, NewRecord, STATE_FILE};
    use crate::record::{Body, TaskStatusSet, WriterInfo};
    use crate::recovery::CUT_SYNCS;

    /// A Decision row as the Decision file holds it.
    const DECISION: &str = r#"{"key": "D17", "at": "2027-01-10T16:40:02Z", "title": "Keep one cache", "ruling": "One cache per repository.", "supersedes": [], "by": "operator:OP-0001"}"#;

    /// A managed repository in `dir` whose `state` stream holds a header
    /// and `tasks` Task status lines and whose Decision file holds one
    /// row.
    fn repository(dir: &Path, tasks: u32) -> Result<Repo, Box<dyn Error>> {
        let repo = Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        };
        let writer = WriterInfo {
            version: "0.1.0-dev.1".parse()?,
            instance: Instance::parse("default")?,
        };
        let mut log = Log::open(&repo, "ABC".parse()?, writer, |_| ())?;
        for number in 1..=tasks {
            log.append(NewRecord {
                actor: "hub".to_owned(),
                body: Body::TaskStatus(TaskStatusSet {
                    task: format!("ABC-{number:04}").parse()?,
                    status: TaskStatus::Planned,
                    request: None,
                }),
            })?;
        }
        create_parent(&repo.decisions())?;
        fs::write(repo.decisions(), format!("{DECISION}\n"))?;
        Ok(repo)
    }

    fn state_stream(repo: &Repo) -> PathBuf {
        repo.runtime_path(RuntimeKind::Log).join(STATE_FILE)
    }

    #[test]
    fn replay_feeds_the_lines_read_holds_and_returns_its_committed_tier()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = repository(dir.path(), 3)?;

        let mut fed = Vec::new();
        let committed = replay(&repo, |record| fed.push(record))?;
        let tiers = read(&repo)?;
        assert_eq!(fed.len(), 4, "the header and three lines");
        assert_eq!(fed, tiers.state);
        assert_eq!(committed.seals, tiers.seals);
        assert_eq!(committed.decisions, tiers.decisions);
        assert_eq!(committed.decisions.len(), 1);
        Ok(())
    }

    #[test]
    fn replay_of_a_missing_log_feeds_nothing_and_creates_no_log_folder()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };

        let mut fed = 0;
        let committed = replay(&repo, |_| fed += 1)?;
        assert_eq!(fed, 0);
        assert_eq!(
            committed,
            Committed {
                seals: Vec::new(),
                decisions: Vec::new(),
            }
        );
        assert!(!repo.runtime_path(RuntimeKind::Log).exists());
        Ok(())
    }

    #[test]
    fn replay_refuses_a_seq_gap_after_feeding_only_the_lines_before_it()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = repository(dir.path(), 3)?;
        let path = state_stream(&repo);
        let mut lines: Vec<String> = fs::read_to_string(&path)?
            .lines()
            .map(str::to_owned)
            .collect();
        lines.remove(2);
        fs::write(&path, format!("{}\n", lines.join("\n")))?;

        let mut fed = Vec::new();
        let refused = replay(&repo, |record| fed.push(record.seq));
        assert!(
            matches!(
                refused,
                Err(StoreError::Chain {
                    defect: ChainDefect::SeqGap { expected: 2 },
                    seq: Some(3),
                    ..
                })
            ),
            "{refused:?}"
        );
        assert_eq!(fed, [0, 1]);
        Ok(())
    }

    #[test]
    fn replay_skips_a_torn_last_line() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = repository(dir.path(), 1)?;
        let path = state_stream(&repo);
        let mut file = OpenOptions::new().append(true).open(&path)?;
        file.write_all(br#"{"seq": 2, "kind": "task.st"#)?;

        let mut fed = Vec::new();
        replay(&repo, |record| fed.push(record.seq))?;
        assert_eq!(fed, [0, 1]);
        Ok(())
    }

    #[test]
    fn replay_refuses_a_bad_decision_line_after_feeding_every_line() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = repository(dir.path(), 2)?;
        fs::write(repo.decisions(), "{\"key\": \n")?;

        let mut fed = 0;
        let refused = replay(&repo, |_| fed += 1);
        assert!(
            matches!(refused, Err(StoreError::Decision { line: 1, .. })),
            "{refused:?}"
        );
        assert_eq!(fed, 3);
        Ok(())
    }

    #[test]
    fn read_committed_reads_the_seals_and_decisions_and_leaves_the_stream_unread()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = repository(dir.path(), 1)?;
        fs::write(state_stream(&repo), "not a record\n")?;

        assert!(matches!(
            read(&repo),
            Err(StoreError::Chain {
                defect: ChainDefect::Unreadable(_),
                ..
            })
        ));
        let committed = read_committed(&repo)?;
        assert!(committed.seals.is_empty());
        assert_eq!(committed.decisions.len(), 1);
        Ok(())
    }

    #[test]
    fn cut_syncs_the_partial_row_cut_before_an_append() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        let path = repo.decisions();
        create_parent(&path)?;
        fs::write(&path, br#"{"key": "D1", "at": "#)?;

        let before = CUT_SYNCS.with(std::cell::Cell::get);
        append_decisions(&repo, &[], &CommittedWriter::ship_open())?;
        assert_eq!(CUT_SYNCS.with(std::cell::Cell::get), before + 1);
        assert_eq!(fs::read(&path)?, b"");
        Ok(())
    }
}
