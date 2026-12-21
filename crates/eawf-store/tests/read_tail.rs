//! Readers over a log whose last line is still being written: the
//! committed-tier reader and the full chain check take every whole line
//! before a partial last line and write nothing, while the writer's open
//! still cuts that line.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::committed::read;
use eawf_store::error::{ChainDefect, StoreError};
use eawf_store::log::{Clock, Log, NewRecord, verify_chain};
use eawf_store::record::{Body, Record, RunStatusSet, TaskStatusSet, WriterInfo};
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// 2027-01-14T09:12:40.118Z.
const JAN_14_MS: u64 = 1_799_917_960_118;
/// 2027-02-01T00:00:00.000Z.
const FEB_1_MS: u64 = 1_801_440_000_000;

const STATE_FILE: &str = "state.jsonl";
const JAN_FILE: &str = "run-2027-01.jsonl";
const FEB_FILE: &str = "run-2027-02.jsonl";

/// A clock the test moves by hand; the log holds a clone.
#[derive(Debug, Clone)]
struct FakeClock(Rc<Cell<SystemTime>>);

impl FakeClock {
    fn set_millis(&self, millis: u64) {
        self.0.set(UNIX_EPOCH + Duration::from_millis(millis));
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        self.0.get()
    }
}

/// A managed repository in a temporary folder and the clock its log reads.
struct Fixture {
    _dir: TempDir,
    repo: Repo,
    clock: FakeClock,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        let clock = FakeClock(Rc::new(Cell::new(UNIX_EPOCH)));
        clock.set_millis(JAN_14_MS);
        Ok(Self {
            _dir: dir,
            repo,
            clock,
        })
    }

    /// Opens the log, feeding what it replays to `sink`.
    fn replaying(&self, sink: impl FnMut(Record)) -> Result<Log<FakeClock>, StoreError> {
        Log::with_clock(&self.repo, project()?, writer()?, self.clock.clone(), sink)
    }

    fn log(&self) -> Result<Log<FakeClock>, StoreError> {
        self.replaying(|_| ())
    }

    fn path(&self, file: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?.join(file))
    }

    /// Every file under the repository root and its bytes.
    fn snapshot(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.repo.main_root.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path.clone(), fs::read(&path)?);
                }
            }
        }
        Ok(files)
    }

    /// Appends `record` through a fresh log, then cuts the file `file` back
    /// to the middle of the line that append wrote, as a write in flight
    /// leaves it.
    fn partial_append(&self, file: &str, record: NewRecord) -> TestResult {
        let path = self.path(file)?;
        let before = fs::read(&path)?;
        self.log()?.append(record)?;
        let after = fs::read(&path)?;
        fs::write(
            &path,
            &after[..before.len() + (after.len() - before.len()) / 2],
        )?;
        Ok(())
    }
}

fn project() -> Result<ProjectCode, StoreError> {
    "ABC".parse().map_err(|e| encode(&e))
}

fn writer() -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse("default").map_err(|e| encode(&e))?,
    })
}

fn encode(error: &impl Display) -> StoreError {
    StoreError::Encode {
        kind: "fixture",
        reason: error.to_string(),
    }
}

fn task(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "agent".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("ABC-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::ALL[number as usize % TaskStatus::ALL.len()],
            request: None,
        }),
    })
}

fn run(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet {
            run: format!("RUN-{number:08}").parse::<RunKey>()?,
            status: RunStatus::ALL[number as usize % RunStatus::ALL.len()],
            request: None,
        }),
    })
}

fn seqs(records: &[Record]) -> Vec<u64> {
    records.iter().map(|record| record.seq).collect()
}

/// Flips one hex digit of the `prev` digest on line `index` of `bytes`.
fn edit_prev(bytes: &mut [u8], index: usize) -> TestResult {
    const PREV: &[u8] = b"\"prev\":\"sha256:";
    let start: usize = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .take(index)
        .map(<[u8]>::len)
        .sum();
    let at = bytes[start..]
        .windows(PREV.len())
        .position(|window| window == PREV)
        .ok_or("line has no prev")?
        + start
        + PREV.len();
    bytes[at] = if bytes[at] == b'0' { b'1' } else { b'0' };
    Ok(())
}

#[test]
fn read_tolerates_partial_tail() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(task(0)?)?;
    log.append(task(1)?)?;
    drop(log);
    fixture.partial_append(STATE_FILE, task(2)?)?;
    let path = fixture.path(STATE_FILE)?;
    let partial = fs::read(&path)?;
    assert_ne!(partial.last(), Some(&b'\n'));
    let snapshot = fixture.snapshot()?;

    assert_eq!(seqs(&read(&fixture.repo)?.state), [0, 1, 2]);
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 3);
    assert_eq!(fixture.snapshot()?, snapshot);

    let mut replayed = Vec::new();
    let mut log = fixture.replaying(|record| replayed.push(record))?;
    assert_eq!(seqs(&replayed), [0, 1, 2]);
    assert_eq!(log.append(task(3)?)?.seq, 3);
    drop(log);
    assert_eq!(fs::read(&path)?.last(), Some(&b'\n'));
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 4);

    let mut edited = partial;
    edit_prev(&mut edited, 2)?;
    fs::write(&path, &edited)?;
    let refused = verify_chain(&fixture.repo);
    assert!(
        matches!(
            &refused,
            Err(StoreError::Chain {
                seq: Some(2),
                defect: ChainDefect::Prev,
                ..
            })
        ),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn read_skips_a_partial_first_line() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.log()?.append(task(0)?)?;
    let path = fixture.path(STATE_FILE)?;
    let bytes = fs::read(&path)?;
    let first = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or("no line")?;
    fs::write(&path, &bytes[..first / 2])?;
    let snapshot = fixture.snapshot()?;

    assert!(read(&fixture.repo)?.state.is_empty());
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 0);
    assert_eq!(fixture.snapshot()?, snapshot);
    Ok(())
}

#[test]
fn verify_refuses_an_unterminated_line_of_an_older_run_segment() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(run(1)?)?;
    fixture.clock.set_millis(FEB_1_MS);
    log.append(run(2)?)?;
    drop(log);
    fixture.partial_append(FEB_FILE, run(3)?)?;
    let path = fixture.path(JAN_FILE)?;
    let mut bytes = fs::read(&path)?;
    bytes.pop();
    fs::write(&path, &bytes)?;

    let refused = verify_chain(&fixture.repo);
    assert!(
        matches!(
            &refused,
            Err(StoreError::Chain {
                file,
                seq: Some(1),
                defect: ChainDefect::Unterminated,
                ..
            }) if file == JAN_FILE
        ),
        "{refused:?}"
    );
    Ok(())
}
