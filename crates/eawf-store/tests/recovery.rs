//! Store recovery on open: the cut of a torn last line, the refusal of a
//! whole last line with a wrong `prev`, the exclusive writer lock across
//! processes, and the ordered replay of the `state` stream.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Instance, Repo, RuntimeFile, RuntimeKind};
use eawf_model::keys::{CriterionKey, Digest, ProjectCode, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::error::{ChainDefect, StoreError};
use eawf_store::log::{Clock, Log, NewRecord, replay_runs, verify_chain};
use eawf_store::record::{
    Body, CriterionEvidence, Record, RunStatusSet, TaskStatusSet, WriterInfo,
};
use eawf_store::relpath::RelPath;
use sha2::{Digest as _, Sha256};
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

/// The helper test a child process runs to hold the writer lock.
const LOCK_CHILD: &str = "writer_lock_child_holds_the_lock_until_stdin_closes";
/// Passes the child the repository root it locks.
const LOCK_ROOT_VAR: &str = "EAWF_TEST_LOCK_ROOT";
/// The text that ends the child's line once it holds the lock.
const LOCKED: &str = "writer lock held";

/// A clock the test moves by hand; the log holds a clone.
#[derive(Debug, Clone)]
struct FakeClock(Rc<Cell<SystemTime>>);

impl FakeClock {
    fn at_millis(millis: u64) -> Self {
        Self(Rc::new(Cell::new(time(millis))))
    }

    fn set_millis(&self, millis: u64) {
        self.0.set(time(millis));
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        self.0.get()
    }
}

fn time(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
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
        Ok(Self {
            _dir: dir,
            repo,
            clock: FakeClock::at_millis(JAN_14_MS),
        })
    }

    /// Opens the log, dropping what it replays.
    fn log(&self) -> Result<Log<FakeClock>, StoreError> {
        self.replaying(|_| ())
    }

    /// Opens the log, feeding what it replays to `sink`.
    fn replaying(&self, sink: impl FnMut(Record)) -> Result<Log<FakeClock>, StoreError> {
        Log::with_clock(&self.repo, project()?, writer()?, self.clock.clone(), sink)
    }

    /// Opens the log and returns every `state` record it replays, or the
    /// records replayed before the refusal with the refusal.
    fn replay(&self) -> (Vec<Record>, Result<(), StoreError>) {
        let mut seen = Vec::new();
        let opened = self.replaying(|record| seen.push(record)).map(drop);
        (seen, opened)
    }

    fn path(&self, file: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?.join(file))
    }

    fn lock_path(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime_file(RuntimeFile::WriterLock)?)
    }

    /// The lines of a segment file, newlines removed.
    fn lines(&self, file: &str) -> Result<Vec<String>, Box<dyn Error>> {
        let text = fs::read_to_string(self.path(file)?)?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    fn write_lines(&self, file: &str, lines: &[String]) -> TestResult {
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(self.path(file)?, text)?;
        Ok(())
    }

    /// Every file under the repository root and its bytes, but the writer
    /// lock, which Windows locks against reads while a log holds it.
    fn snapshot(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        let lock = self.lock_path()?;
        let mut files = BTreeMap::new();
        let mut folders = vec![self.repo.main_root.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path != lock {
                    files.insert(path.clone(), fs::read(&path)?);
                }
            }
        }
        Ok(files)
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

/// A `state` record whose line is longer than `len` bytes.
fn long_record(len: usize) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "agent".to_owned(),
        body: Body::CriterionEvidence(CriterionEvidence {
            task: "ABC-0141".parse::<TaskKey>()?,
            criterion: "c1".parse::<CriterionKey>()?,
            path: RelPath::try_from("a".repeat(len))?,
            sha256: format!("sha256:{}", "9f".repeat(32)).parse::<Digest>()?,
        }),
    })
}

fn digest_of(line: &str) -> String {
    let hex: String = Sha256::digest(line.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// A state stream of a header and `count` `task.status` lines.
fn state_log(fixture: &Fixture, count: u32) -> TestResult {
    let mut log = fixture.log()?;
    for number in 0..count {
        log.append(task(number)?)?;
    }
    Ok(())
}

/// Appends `record` through a fresh log, then cuts the file `file` back
/// to the middle of the line that append wrote, as a write cut short does.
/// Returns the file's bytes before the append.
fn torn_append(
    fixture: &Fixture,
    file: &str,
    record: NewRecord,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let path = fixture.path(file)?;
    let before = fs::read(&path)?;
    fixture.log()?.append(record)?;
    let after = fs::read(&path)?;
    fs::write(
        &path,
        &after[..before.len() + (after.len() - before.len()) / 2],
    )?;
    Ok(before)
}

/// Rewrites `lines` with the `seq` values `seqs`, each `prev` the digest
/// of the rewritten line before it, so only the `seq` order is broken.
fn rechain(lines: &[String], seqs: &[u64]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut out: Vec<String> = Vec::new();
    for (line, seq) in lines.iter().zip(seqs) {
        let mut record = Record::parse_line(line)?;
        record.seq = *seq;
        record.prev = out.last().map(|line| digest_of(line).parse()).transpose()?;
        out.push(record.to_line()?);
    }
    Ok(out)
}

fn seqs(records: &[Record]) -> Vec<u64> {
    records.iter().map(|record| record.seq).collect()
}

fn chain_error(file: &str, segment: &str, seq: Option<u64>, defect: ChainDefect) -> StoreError {
    StoreError::Chain {
        file: file.to_owned(),
        segment: Some(segment.to_owned()),
        seq,
        defect,
    }
}

// Torn-tail repair.

#[test]
fn recovery_torn_tail_cuts_a_partial_state_line_and_reuses_its_seq() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 3)?;
    let before = torn_append(&fixture, STATE_FILE, task(3)?)?;
    assert_ne!(fs::read(fixture.path(STATE_FILE)?)?, before);

    let mut log = fixture.log()?;
    assert_eq!(fs::read(fixture.path(STATE_FILE)?)?, before);
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 4);
    assert_eq!(log.append(task(4)?)?.seq, 4);
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 5);
    Ok(())
}

#[test]
fn recovery_torn_tail_cuts_a_partial_line_of_the_current_run_segment() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(run(1)?)?;
    log.append(run(2)?)?;
    drop(log);
    let before = torn_append(&fixture, JAN_FILE, run(3)?)?;

    let mut log = fixture.log()?;
    assert_eq!(fs::read(fixture.path(JAN_FILE)?)?, before);
    assert_eq!(verify_chain(&fixture.repo)?.run_lines, 3);
    assert_eq!(log.append(run(4)?)?.seq, 3);
    assert_eq!(verify_chain(&fixture.repo)?.run_lines, 4);
    Ok(())
}

#[test]
fn recovery_torn_tail_cuts_a_whole_record_missing_only_its_newline() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 2)?;
    let path = fixture.path(STATE_FILE)?;
    let whole = fs::read(&path)?;
    let lines = fixture.lines(STATE_FILE)?;
    let kept = whole.len() - lines[2].len() - 1;
    fs::write(&path, &whole[..whole.len() - 1])?;

    let mut log = fixture.log()?;
    assert_eq!(fs::read(&path)?, whole[..kept]);
    assert_eq!(log.append(task(9)?)?.seq, 2);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

#[test]
fn recovery_torn_tail_cuts_a_newline_ended_last_line_that_is_not_json() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 2)?;
    let path = fixture.path(STATE_FILE)?;
    let before = fs::read(&path)?;
    let mut torn = before.clone();
    torn.extend_from_slice(b"\0\0{\"seq\":3,\n");
    fs::write(&path, &torn)?;

    fixture.log()?;
    assert_eq!(fs::read(&path)?, before);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

#[test]
fn recovery_torn_tail_cuts_a_torn_first_line_to_an_empty_file() -> TestResult {
    let fixture = Fixture::new()?;
    fs::write(fixture.path(STATE_FILE)?, b"{\"seq\":0,\"prev\":nu")?;

    let mut log = fixture.log()?;
    assert!(fs::read(fixture.path(STATE_FILE)?)?.is_empty());
    assert_eq!(log.append(task(1)?)?.seq, 1);
    assert_eq!(verify_chain(&fixture.repo)?.state_lines, 2);
    Ok(())
}

#[test]
fn recovery_torn_tail_finds_the_lines_before_the_cut_past_one_read_step() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(long_record(20_000)?)?;
    log.append(long_record(30_000)?)?;
    drop(log);
    let before = torn_append(&fixture, STATE_FILE, long_record(40_000)?)?;

    let mut log = fixture.log()?;
    assert_eq!(fs::read(fixture.path(STATE_FILE)?)?, before);
    assert_eq!(log.append(task(4)?)?.seq, 3);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

#[test]
fn recovery_torn_tail_reads_only_the_end_of_a_file_longer_than_one_read_step() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 100)?;
    assert!(fs::read(fixture.path(STATE_FILE)?)?.len() > 16_384);
    let before = torn_append(&fixture, STATE_FILE, task(100)?)?;

    let mut log = fixture.log()?;
    assert_eq!(fs::read(fixture.path(STATE_FILE)?)?, before);
    assert_eq!(log.append(task(101)?)?.seq, 101);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

#[test]
fn recovery_torn_tail_refuses_a_torn_last_line_of_an_older_run_segment() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(run(1)?)?;
    fixture.clock.set_millis(FEB_1_MS);
    log.append(run(2)?)?;
    drop(log);
    let path = fixture.path(JAN_FILE)?;
    let mut bytes = fs::read(&path)?;
    bytes.pop();
    fs::write(&path, &bytes)?;
    let snapshot = fixture.snapshot()?;

    let refused = fixture.log().err();
    let expected = chain_error(JAN_FILE, "2027-01", None, ChainDefect::Unterminated);
    assert_eq!(refused, Some(expected));
    assert_eq!(fixture.snapshot()?, snapshot);
    Ok(())
}

// A whole last line with a wrong `prev`.

#[test]
fn recovery_last_line_prev_refuses_a_wrong_prev_and_leaves_every_file_unchanged() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 3)?;
    let mut lines = fixture.lines(STATE_FILE)?;
    let mut last = Record::parse_line(&lines[3])?;
    last.prev = Some(digest_of(&lines[1]).parse()?);
    lines[3] = last.to_line()?;
    fixture.write_lines(STATE_FILE, &lines)?;
    let snapshot = fixture.snapshot()?;

    let (replayed, refused) = fixture.replay();
    assert_eq!(
        refused,
        Err(chain_error(STATE_FILE, "1", Some(3), ChainDefect::Prev))
    );
    assert!(replayed.is_empty());
    assert_eq!(fixture.snapshot()?, snapshot);
    Ok(())
}

#[test]
fn recovery_last_line_prev_checks_a_lone_header_against_the_previous_segment() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.log()?;
    log.append(run(1)?)?;
    fixture.clock.set_millis(FEB_1_MS);
    log.append(run(2)?)?;
    drop(log);
    let mut february = fixture.lines(FEB_FILE)?;
    february.truncate(1);
    let mut header = Record::parse_line(&february[0])?;
    header.prev = Some(digest_of(&fixture.lines(JAN_FILE)?[0]).parse()?);
    february[0] = header.to_line()?;
    fixture.write_lines(FEB_FILE, &february)?;
    let snapshot = fixture.snapshot()?;

    let refused = fixture.log().err();
    let expected = chain_error(FEB_FILE, "2027-02", Some(2), ChainDefect::Prev);
    assert_eq!(refused, Some(expected));
    assert_eq!(fixture.snapshot()?, snapshot);
    Ok(())
}

// The exclusive writer lock.

/// A child process that is killed and reaped when dropped, so it never
/// outlives the test, whichever way the test ends.
struct LockHolder(Child);

impl LockHolder {
    /// Starts a child running [`LOCK_CHILD`] on `root` and waits until it
    /// reports holding the lock.
    fn start(root: &Path) -> Result<Self, Box<dyn Error>> {
        let child = Command::new(std::env::current_exe()?)
            .args([
                LOCK_CHILD,
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(LOCK_ROOT_VAR, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut holder = Self(child);
        let stdout = holder.0.stdout.take().ok_or("the child has no stdout")?;
        // The harness prints the test's name on the same line first.
        for line in BufReader::new(stdout).lines() {
            if line?.ends_with(LOCKED) {
                return Ok(holder);
            }
        }
        let status = holder.0.wait()?;
        Err(format!("the child ended without taking the lock: {status}").into())
    }
}

impl Drop for LockHolder {
    fn drop(&mut self) {
        // The child may have ended already; either way it is reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Holds the writer lock of the root a parent test passes, until its stdin
/// closes: the parent kills it, or the parent's death closes the pipe.
#[test]
#[ignore = "run by writer_lock_exclusive tests in a child process"]
fn writer_lock_child_holds_the_lock_until_stdin_closes() -> TestResult {
    let Some(root) = std::env::var_os(LOCK_ROOT_VAR) else {
        return Ok(());
    };
    let repo = Repo {
        main_root: PathBuf::from(root),
        class: Class::Managed,
    };
    let _log = Log::open(&repo, project()?, writer()?, |_| ())?;
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{LOCKED}")?;
    stdout.flush()?;
    std::io::stdin().read_to_end(&mut Vec::new())?;
    Ok(())
}

#[test]
fn writer_lock_exclusive_across_processes_and_released_when_the_holder_dies() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 2)?;
    let lock_path = fixture.lock_path()?;
    let snapshot = fixture.snapshot()?;

    let mut holder = LockHolder::start(&fixture.repo.main_root)?;
    let refused = fixture.log().err();
    assert_eq!(
        refused,
        Some(StoreError::LockHeld {
            path: lock_path.clone()
        })
    );
    assert_eq!(fixture.snapshot()?, snapshot);

    holder.0.kill()?;
    holder.0.wait()?;
    assert!(lock_path.exists());
    let mut log = fixture.log()?;
    assert_eq!(log.append(task(2)?)?.seq, 3);
    Ok(())
}

#[test]
fn writer_lock_exclusive_inside_one_process_and_the_file_outlives_the_log() -> TestResult {
    let fixture = Fixture::new()?;
    let first = fixture.log()?;
    let lock_path = fixture.lock_path()?;
    let snapshot = fixture.snapshot()?;

    let refused = fixture.log().err();
    assert_eq!(
        refused,
        Some(StoreError::LockHeld {
            path: lock_path.clone()
        })
    );
    assert_eq!(fixture.snapshot()?, snapshot);

    drop(first);
    assert!(lock_path.exists());
    let mut log = fixture.log()?;
    assert_eq!(log.append(task(1)?)?.seq, 1);
    assert!(lock_path.exists());
    Ok(())
}

// The ordered replay of `state`.

#[test]
fn recovery_replay_order_feeds_every_state_line_in_seq_order() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 5)?;
    fixture.log()?.append(run(1)?)?;
    let expected = fixture
        .lines(STATE_FILE)?
        .iter()
        .map(|line| Record::parse_line(line))
        .collect::<Result<Vec<_>, _>>()?;

    let (replayed, opened) = fixture.replay();
    opened?;
    assert_eq!(seqs(&replayed), [0, 1, 2, 3, 4, 5]);
    assert_eq!(replayed, expected);
    Ok(())
}

#[test]
fn recovery_replay_order_feeds_nothing_for_an_absent_state_stream() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.log()?.append(run(1)?)?;
    let (replayed, opened) = fixture.replay();
    opened?;
    assert!(replayed.is_empty());
    Ok(())
}

#[test]
fn recovery_replay_order_refuses_a_seq_gap_and_feeds_nothing_past_it() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 4)?;
    let lines = rechain(&fixture.lines(STATE_FILE)?, &[0, 1, 3, 4, 5])?;
    fixture.write_lines(STATE_FILE, &lines)?;

    let (replayed, refused) = fixture.replay();
    let expected = chain_error(
        STATE_FILE,
        "1",
        Some(3),
        ChainDefect::SeqGap { expected: 2 },
    );
    assert_eq!(refused, Err(expected));
    assert_eq!(seqs(&replayed), [0, 1]);
    Ok(())
}

#[test]
fn recovery_replay_order_refuses_a_repeated_seq_and_feeds_nothing_past_it() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 4)?;
    let lines = rechain(&fixture.lines(STATE_FILE)?, &[0, 1, 1, 2, 3])?;
    fixture.write_lines(STATE_FILE, &lines)?;

    let (replayed, refused) = fixture.replay();
    let expected = chain_error(
        STATE_FILE,
        "1",
        Some(1),
        ChainDefect::SeqGap { expected: 2 },
    );
    assert_eq!(refused, Err(expected));
    assert_eq!(seqs(&replayed), [0, 1]);
    Ok(())
}

#[test]
fn recovery_replay_order_refuses_a_stream_that_does_not_start_at_seq_0() -> TestResult {
    let fixture = Fixture::new()?;
    state_log(&fixture, 2)?;
    let lines = rechain(&fixture.lines(STATE_FILE)?, &[1, 2, 3])?;
    fixture.write_lines(STATE_FILE, &lines)?;

    let (replayed, refused) = fixture.replay();
    let expected = chain_error(
        STATE_FILE,
        "1",
        Some(1),
        ChainDefect::SeqGap { expected: 0 },
    );
    assert_eq!(refused, Err(expected));
    assert!(replayed.is_empty());
    Ok(())
}

// The run stream's replay.

#[test]
fn replay_runs_feeds_every_segment_skips_a_torn_tail_and_refuses_a_seq_gap() -> TestResult {
    let fixture = Fixture::new()?;
    let log_dir = fixture.repo.runtime(RuntimeKind::Log)?;
    let replay = || {
        let mut seen = Vec::new();
        let replayed = replay_runs(&log_dir, |record| seen.push(record));
        (seen, replayed)
    };
    let (seen, replayed) = replay();
    assert!(seen.is_empty());
    replayed?;

    {
        let mut log = fixture.log()?;
        log.append(run(1)?)?;
        log.append(run(2)?)?;
        fixture.clock.set_millis(FEB_1_MS);
        log.append(run(3)?)?;
    }
    // Headers count in the stream's `seq`, which runs on across months.
    let (seen, replayed) = replay();
    replayed?;
    assert_eq!(seqs(&seen), [0, 1, 2, 3, 4]);

    let mut torn = fs::OpenOptions::new()
        .append(true)
        .open(fixture.path(FEB_FILE)?)?;
    torn.write_all(b"{\"seq\": 5, \"prev\": ")?;
    let (seen, replayed) = replay();
    replayed?;
    assert_eq!(seqs(&seen), [0, 1, 2, 3, 4]);

    let feb = fixture.lines(FEB_FILE)?;
    fixture.write_lines(FEB_FILE, &rechain(&feb[..2], &[3, 5])?)?;
    let (seen, replayed) = replay();
    assert_eq!(seqs(&seen), [0, 1, 2, 3]);
    assert_eq!(
        replayed,
        Err(chain_error(
            FEB_FILE,
            "2027-02",
            Some(5),
            ChainDefect::SeqGap { expected: 4 }
        ))
    );
    Ok(())
}
