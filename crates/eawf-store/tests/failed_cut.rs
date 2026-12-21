//! What a failed cut leaves behind: a rolled-back group whose cut failed
//! replays none of its records once the log is reopened, and a Decision
//! file that ends in part of a row is cut back before the next append,
//! which is refused while that cut fails.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eawf_layout::{Class, CommittedWriter, Instance, Repo, RuntimeKind};
use eawf_model::decision::{DecisionRow, RowOrigin};
use eawf_model::keys::{DecisionKey, ProjectCode};
use eawf_model::status::TaskStatus;
use eawf_store::committed::{append_decisions, read};
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::writer::{Probe, Writer};
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The Decision row example of spec 02.
const DECISION_EXAMPLE: &str = r#"{"key": "D17", "at": "2027-01-10T16:40:02Z", "title": "Keep one cache database per repository", "ruling": "The derived cache is one SQLite file per repository; the log stays the only truth.", "supersedes": ["D9"], "by": "operator:OP-0001"}"#;

/// The start of a Decision row, as a write cut short leaves it.
const PARTIAL_ROW: &[u8] = br#"{"key": "D2", "at": "2027-01-1"#;

/// A managed repository in a temporary folder.
struct Fixture {
    _dir: TempDir,
    repo: Repo,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        Ok(Self { _dir: dir, repo })
    }

    /// Opens the log and returns it with the actor of every `state` line
    /// it replays.
    fn reopen(&self) -> Result<(Log, Vec<String>), Box<dyn Error>> {
        let mut actors = Vec::new();
        let log = Log::open(&self.repo, project()?, writer_info()?, |record| {
            actors.push(record.actor);
        })?;
        Ok((log, actors))
    }

    /// The keys of every row [`read`] finds in the Decision file.
    fn decision_keys(&self) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(read(&self.repo)?
            .decisions
            .iter()
            .map(|row| row.key.to_string())
            .collect())
    }
}

/// A probe that, once armed, fails the next sync after putting a folder
/// in the synced file's place, so the rollback's cut of that file fails
/// too. The file waits beside the folder for the test to put it back.
struct FolderInPlace {
    armed: Arc<AtomicBool>,
}

impl Probe for FolderInPlace {
    fn synced(&mut self, file: &Path) -> io::Result<()> {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        fs::rename(file, moved(file))?;
        fs::create_dir(file)?;
        Err(io::Error::other("injected sync failure"))
    }
}

/// Where [`FolderInPlace`] keeps the file it moved aside.
fn moved(file: &Path) -> PathBuf {
    file.with_extension("moved")
}

fn project() -> Result<ProjectCode, Box<dyn Error>> {
    Ok("ABC".parse()?)
}

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse()?,
        instance: Instance::parse("default")?,
    })
}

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

/// The spec 02 Decision example as `key`.
fn decision(key: &str) -> Result<DecisionRow, Box<dyn Error>> {
    let mut row = DecisionRow::parse(DECISION_EXAMPLE, RowOrigin::Hub)
        .map_err(|error| -> Box<dyn Error> { error.message.into() })?;
    row.key = key.parse::<DecisionKey>()?;
    Ok(row)
}

#[test]
fn failed_cut_of_a_rolled_back_group_replays_none_of_its_records_on_reopen() -> TestResult {
    let fixture = Fixture::new()?;
    let armed = Arc::new(AtomicBool::new(false));
    let (log, _) = fixture.reopen()?;
    let writer = Writer::spawn(
        log,
        FolderInPlace {
            armed: Arc::clone(&armed),
        },
    )?;
    writer.submit(task(1, "durable")?)?.wait()?;
    armed.store(true, Ordering::SeqCst);
    let failed = writer.submit(task(2, "doomed")?)?.wait();
    assert!(
        matches!(failed, Err(StoreError::GroupFailed { .. })),
        "{failed:?}"
    );

    let path = fixture.repo.runtime(RuntimeKind::Log)?.join("state.jsonl");
    fs::remove_dir(&path)?;
    fs::rename(moved(&path), &path)?;
    // The cut failed, so the failed group's whole line is still there.
    assert!(fs::read_to_string(&path)?.contains("doomed"));
    let refused = writer.submit(task(3, "after")?)?.wait();
    assert!(
        matches!(&refused, Err(StoreError::Io { path: failed, .. }) if *failed == path),
        "{refused:?}"
    );
    writer.stop();

    let (_log, actors) = fixture.reopen()?;
    assert_eq!(actors, ["hub", "durable"]);
    Ok(())
}

#[test]
fn failed_cut_partial_decision_row_is_cut_before_the_next_append() -> TestResult {
    let fixture = Fixture::new()?;
    let token = CommittedWriter::ship_open();
    append_decisions(&fixture.repo, &[decision("D1")?], &token)?;
    let path = fixture.repo.decisions();
    let mut torn = fs::read(&path)?;
    torn.extend_from_slice(PARTIAL_ROW);
    fs::write(&path, &torn)?;

    append_decisions(&fixture.repo, &[decision("D3")?], &token)?;
    assert_eq!(fixture.decision_keys()?, ["D1", "D3"]);
    Ok(())
}

#[test]
fn failed_cut_partial_row_alone_is_cut_to_an_empty_file() -> TestResult {
    let fixture = Fixture::new()?;
    let path = fixture.repo.decisions();
    fs::create_dir_all(path.parent().ok_or("the Decision file has a folder")?)?;
    fs::write(&path, PARTIAL_ROW)?;

    append_decisions(&fixture.repo, &[], &CommittedWriter::ship_open())?;
    assert_eq!(fs::read(&path)?, b"");
    append_decisions(
        &fixture.repo,
        &[decision("D3")?],
        &CommittedWriter::ship_open(),
    )?;
    assert_eq!(fixture.decision_keys()?, ["D3"]);
    Ok(())
}

#[test]
fn failed_cut_keeps_a_whole_last_row_and_ends_it_with_a_newline() -> TestResult {
    let fixture = Fixture::new()?;
    let token = CommittedWriter::ship_open();
    append_decisions(&fixture.repo, &[decision("D1")?], &token)?;
    let path = fixture.repo.decisions();
    let whole = fs::read(&path)?;
    fs::write(&path, whole.strip_suffix(b"\n").ok_or("a row ends in LF")?)?;

    append_decisions(&fixture.repo, &[decision("D3")?], &token)?;
    assert_eq!(fixture.decision_keys()?, ["D1", "D3"]);
    assert!(fs::read(&path)?.ends_with(b"\n"));
    Ok(())
}

#[test]
fn failed_cut_refuses_append_decisions_with_io_while_the_partial_row_stays() -> TestResult {
    let fixture = Fixture::new()?;
    let token = CommittedWriter::ship_open();
    append_decisions(&fixture.repo, &[decision("D1")?], &token)?;
    let path = fixture.repo.decisions();
    let mut torn = fs::read(&path)?;
    torn.extend_from_slice(PARTIAL_ROW);
    fs::write(&path, &torn)?;
    // A read-only file opens for reading but not for the cut.
    let writable = fs::metadata(&path)?.permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&path, read_only)?;

    let refused = append_decisions(&fixture.repo, &[decision("D3")?], &token);
    assert!(
        matches!(&refused, Err(StoreError::Io { path: failed, .. }) if *failed == path),
        "{refused:?}"
    );
    assert_eq!(fs::read(&path)?, torn);

    fs::set_permissions(&path, writable)?;
    append_decisions(&fixture.repo, &[decision("D3")?], &token)?;
    assert_eq!(fixture.decision_keys()?, ["D1", "D3"]);
    Ok(())
}
