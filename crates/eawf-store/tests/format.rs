//! The store format: the constants, the found format across segment
//! headers, seals and the configuration file, the refusals of a newer or
//! older store and of a write to a readable older one, and the steps of
//! the store upgrade.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Instance, Repo, RuntimeFile, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::keys::{ProjectCode, QuestionKey, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::error::{FormatRefusal, StoreError};
use eawf_store::format::{FormatPolicy, UpgradeApproval, UpgradeOutcome};
use eawf_store::log::{self, Clock, Log, NewRecord, verify_chain};
use eawf_store::record::{
    Body, Payload, Record, RunStatusSet, SegmentOpen, TaskStatusSet, WriterInfo,
};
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

/// The binary under test.
const THIS_VERSION: &str = "0.1.0-dev.1";

/// The policy where the oldest format read is below the one written.
const READ_2_WRITE_3: FormatPolicy = FormatPolicy {
    read_min: 2,
    write: 3,
};

/// The seal example of spec 02 with its format left open.
const SEAL_TEMPLATE: &str = r#"{
 "format": FORMAT,
 "milestone": "MLS-0012",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"]]}
 ],
 "approvals": [],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
}
"#;

/// A clock the test moves by hand; the log holds a clone.
#[derive(Debug, Clone)]
struct FakeClock(Rc<Cell<SystemTime>>);

impl FakeClock {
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
            clock: FakeClock(Rc::new(Cell::new(time(JAN_14_MS)))),
        })
    }

    /// Opens the log as the binary under test.
    fn open(&self, policy: FormatPolicy) -> Result<Log<FakeClock>, StoreError> {
        self.open_as(policy, &writer(THIS_VERSION, "default")?, |_| {})
    }

    fn open_as(
        &self,
        policy: FormatPolicy,
        writer: &WriterInfo,
        sink: impl FnMut(Record),
    ) -> Result<Log<FakeClock>, StoreError> {
        Log::with_policy(
            &self.repo,
            project()?,
            writer.clone(),
            self.clock.clone(),
            policy,
            sink,
        )
    }

    /// Writes a store whose segment headers carry `format`, as a build of
    /// `version` on instance `dev` that writes that format would: one
    /// `state` record and one `run` record.
    fn store_at(&self, format: u32, version: &str) -> TestResult {
        let policy = FormatPolicy {
            read_min: format,
            write: format,
        };
        let mut log = self.open_as(policy, &writer(version, "dev")?, |_| {})?;
        log.append(task(1)?)?;
        log.append(run(1)?)?;
        Ok(())
    }

    fn seal(&self, format: u32) -> TestResult {
        let path = self.repo.seal("MLS-0012");
        fs::create_dir_all(parent(&path)?)?;
        fs::write(path, SEAL_TEMPLATE.replace("FORMAT", &format.to_string()))?;
        Ok(())
    }

    fn config(&self, schema_version: &str) -> TestResult {
        self.config_text(&format!(
            "schema_version = \"{schema_version}\"\n\n[project]\ncode = \"ABC\"\n"
        ))
    }

    fn config_text(&self, text: &str) -> TestResult {
        let path = self.repo.config();
        fs::create_dir_all(parent(&path)?)?;
        fs::write(path, text)?;
        Ok(())
    }

    fn log_dir(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?)
    }

    fn lines(&self, file: &str) -> Result<Vec<String>, Box<dyn Error>> {
        let text = fs::read_to_string(self.log_dir()?.join(file))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// The sha256 of every file under the repository's `.ea/` folder but
    /// the writer lock, which Windows locks against reads while a log
    /// holds it.
    fn ea_digests(&self) -> Result<BTreeMap<PathBuf, String>, Box<dyn Error>> {
        let lock = self.repo.runtime_file(RuntimeFile::WriterLock)?;
        let mut digests = BTreeMap::new();
        digest_tree(parent(&self.repo.config())?, &lock, &mut digests)?;
        Ok(digests)
    }
}

fn parent(path: &Path) -> Result<&Path, Box<dyn Error>> {
    path.parent().ok_or_else(|| "a path without parent".into())
}

fn digest_tree(folder: &Path, skip: &Path, digests: &mut BTreeMap<PathBuf, String>) -> TestResult {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            digest_tree(&path, skip, digests)?;
        } else if path != skip {
            let hex = Sha256::digest(fs::read(&path)?)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            digests.insert(path, hex);
        }
    }
    Ok(())
}

fn project() -> Result<ProjectCode, StoreError> {
    "ABC".parse().map_err(|e| encode(&e))
}

fn writer(version: &str, instance: &str) -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: version.parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse(instance).map_err(|e| encode(&e))?,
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
        actor: "operator:OP-0001".to_owned(),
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
        body: Body::RunStatus(RunStatusSet::moved(
            format!("RUN-{number:08}").parse::<RunKey>()?,
            RunStatus::ALL[number as usize % RunStatus::ALL.len()],
            None,
        )),
    })
}

fn approval() -> Result<UpgradeApproval, Box<dyn Error>> {
    Ok(UpgradeApproval {
        question: "ACT-0044".parse::<QuestionKey>()?,
    })
}

fn segment_open(line: &str) -> Result<Option<SegmentOpen>, StoreError> {
    Ok(match Record::parse_line(line)?.payload {
        Payload::Inline(Body::SegmentOpen(open)) => Some(open),
        Payload::Inline(_) | Payload::Blob { .. } => None,
    })
}

/// The formats of every `segment.open` line of `lines`.
fn header_formats(lines: &[String]) -> Result<Vec<u32>, StoreError> {
    let mut formats = Vec::new();
    for line in lines {
        if let Some(open) = segment_open(line)? {
            formats.push(open.format);
        }
    }
    Ok(formats)
}

/// Asserts that `error` is the refusal of an `older` or a newer store,
/// with the found format `found` and the exact text `text`, exiting 6.
fn assert_format_refusal(error: &StoreError, older: bool, found: u32, text: &str) -> TestResult {
    let refusal: &FormatRefusal = match (error, older) {
        (StoreError::FormatNewer(refusal), false) | (StoreError::FormatOlder(refusal), true) => {
            refusal
        }
        _ => return Err(format!("expected a format refusal, got {error:?}").into()),
    };
    assert_eq!(refusal.found, found);
    assert_eq!(refusal.reads_up_to, FORMAT_WRITE);
    assert_eq!(error.code(), ErrorCode::StoreFormatNewer);
    assert_eq!(error.code().exit(), Some(ExitCode::NeedsOperator));
    assert_eq!(error.to_string(), text);
    Ok(())
}

#[test]
fn format_constants_read_min_and_write_are_two() {
    assert_eq!(FORMAT_READ_MIN, 2);
    assert_eq!(FORMAT_WRITE, 2);
    assert_eq!(log::FORMAT_WRITE, FORMAT_WRITE);
    assert_eq!(
        FormatPolicy::BUILT,
        FormatPolicy {
            read_min: 2,
            write: 2
        }
    );
}

#[test]
fn format_constants_new_store_headers_carry_format_two() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = Log::with_clock(
        &fixture.repo,
        project()?,
        writer(THIS_VERSION, "default")?,
        fixture.clock.clone(),
        |_| {},
    )?;
    log.append(task(1)?)?;
    log.append(run(1)?)?;
    fixture.clock.set_millis(FEB_1_MS);
    log.append(run(2)?)?;
    assert_eq!(header_formats(&fixture.lines(STATE_FILE)?)?, [2]);
    assert_eq!(header_formats(&fixture.lines(JAN_FILE)?)?, [2]);
    assert_eq!(header_formats(&fixture.lines(FEB_FILE)?)?, [2]);
    Ok(())
}

#[test]
fn format_constants_found_format_is_highest_of_headers_seals_and_config() -> TestResult {
    // Under a policy writing format 4, a store of format 3 reads and
    // refuses its first write naming the format it found.
    let read_2_write_4 = FormatPolicy {
        read_min: 2,
        write: 4,
    };
    for (header, seal, config) in [(3, 2, "2.0"), (2, 3, "2.0"), (2, 2, "3.0")] {
        let fixture = Fixture::new()?;
        fixture.store_at(header, "0.2.0")?;
        fixture.seal(seal)?;
        fixture.config(config)?;
        let mut log = fixture.open(read_2_write_4)?;
        let refused = log.append(task(2)?);
        assert!(
            matches!(refused, Err(StoreError::UpgradeRequired { found: 3, .. })),
            "headers {header}, seal {seal}, config {config}: {refused:?}"
        );
    }
    Ok(())
}

#[test]
fn format_constants_config_schema_version_two_reads_as_format_two() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.config("2.0")?;
    let refused = fixture.open(READ_2_WRITE_3)?.append(task(1)?);
    assert!(
        matches!(refused, Err(StoreError::UpgradeRequired { found: 2, .. })),
        "{refused:?}"
    );
    // The built policy writes format 2, so the same store takes writes.
    fixture.open(FormatPolicy::BUILT)?.append(task(1)?)?;
    Ok(())
}

#[test]
fn format_constants_empty_store_takes_writes_under_any_policy() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = fixture.open(READ_2_WRITE_3)?;
    log.append(task(1)?)?;
    assert_eq!(header_formats(&fixture.lines(STATE_FILE)?)?, [3]);
    Ok(())
}

#[test]
fn format_constants_seal_breaking_its_model_refuses_open() -> TestResult {
    let fixture = Fixture::new()?;
    let path = fixture.repo.seal("MLS-0012");
    fs::create_dir_all(parent(&path)?)?;
    fs::write(&path, "{\"format\": 2}\n")?;
    let refused = fixture.open(FormatPolicy::BUILT);
    assert!(
        matches!(&refused, Err(StoreError::Seal { path: found, .. }) if *found == path),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn format_constants_files_beside_seals_are_not_read() -> TestResult {
    let fixture = Fixture::new()?;
    let folder = parent(&fixture.repo.seal("MLS-0012"))?.to_path_buf();
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("decisions.jsonl"), "not a seal\n")?;
    fs::write(folder.join("MLS-12.json"), "not a seal\n")?;
    fs::write(folder.join("notes.json"), "not a seal\n")?;
    fixture.open(FormatPolicy::BUILT)?.append(task(1)?)?;
    Ok(())
}

#[test]
fn format_constants_config_failing_its_load_refuses_open() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.config_text("schema_version = \"2.1\"\n\n[project]\ncode = \"ABC\"\n")?;
    let refused = fixture.open(FormatPolicy::BUILT);
    let Err(StoreError::Config { error }) = &refused else {
        return Err(format!("expected a configuration refusal, got {refused:?}").into());
    };
    assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
    Ok(())
}

#[test]
fn format_newer_refused_for_each_source_at_format_three() -> TestResult {
    let unknown = format!(
        "store_format_newer: ABC was written by eawf unknown (instance unknown, format 3); this eawf {THIS_VERSION} reads up to format 2"
    );
    let by_header = format!(
        "store_format_newer: ABC was written by eawf 0.2.0 (instance dev, format 3); this eawf {THIS_VERSION} reads up to format 2"
    );
    for (header, seal, config, text) in [
        (3, 2, "2.0", &by_header),
        (2, 3, "2.0", &unknown),
        (2, 2, "3.0", &unknown),
    ] {
        let fixture = Fixture::new()?;
        fixture.store_at(header, "0.2.0")?;
        fixture.seal(seal)?;
        fixture.config(config)?;
        let before = fixture.ea_digests()?;
        let Err(error) = fixture.open(FormatPolicy::BUILT) else {
            return Err(format!("headers {header}, seal {seal}, config {config}: opened").into());
        };
        assert_format_refusal(&error, false, 3, text)?;
        assert_eq!(fixture.ea_digests()?, before);
    }
    Ok(())
}

#[test]
fn format_newer_refused_for_format_one_with_the_upgrade_hint() -> TestResult {
    let by_header = format!(
        "store_format_newer: ABC was written by eawf 0.0.9 (instance dev, format 1); this eawf {THIS_VERSION} reads up to format 2; run eawf store upgrade ABC with a newer eawf"
    );
    for with_seal_and_config in [false, true] {
        let fixture = Fixture::new()?;
        fixture.store_at(1, "0.0.9")?;
        if with_seal_and_config {
            fixture.seal(1)?;
            fixture.config("1.0")?;
        }
        let before = fixture.ea_digests()?;
        let Err(error) = fixture.open(FormatPolicy::BUILT) else {
            return Err("a format 1 store opened".into());
        };
        assert_format_refusal(&error, true, 1, &by_header)?;
        assert_eq!(fixture.ea_digests()?, before);
    }
    Ok(())
}

#[test]
fn format_newer_refused_before_a_torn_line_is_cut() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(3, "0.2.0")?;
    let path = fixture.log_dir()?.join(STATE_FILE);
    let mut bytes = fs::read(&path)?;
    bytes.extend_from_slice(b"{\"seq\":2,\"kind\":\"segment.open\",\"data\":{\"format\":9");
    fs::write(&path, &bytes)?;
    let before = fixture.ea_digests()?;
    let Err(error) = fixture.open(FormatPolicy::BUILT) else {
        return Err("a format 3 store opened".into());
    };
    // The torn header is no format carrier: the refusal names format 3.
    assert!(
        matches!(&error, StoreError::FormatNewer(refusal) if refusal.found == 3),
        "{error:?}"
    );
    assert_eq!(fixture.ea_digests()?, before);
    Ok(())
}

#[test]
fn format_upgrade_required_on_first_write_of_an_older_readable_store() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(2, THIS_VERSION)?;
    let mut replayed = Vec::new();
    let mut log = fixture.open_as(READ_2_WRITE_3, &writer("0.2.0", "default")?, |record| {
        replayed.push(record.seq)
    })?;
    assert_eq!(replayed, [0, 1]);
    let before = fixture.ea_digests()?;
    for record in [task(2)?, run(2)?] {
        let error = match log.append(record) {
            Ok(written) => return Err(format!("appended {written:?}").into()),
            Err(error) => error,
        };
        assert!(
            matches!(error, StoreError::UpgradeRequired { found: 2, .. }),
            "{error:?}"
        );
        assert_eq!(error.code(), ErrorCode::StoreUpgradeRequired);
        assert_eq!(error.code().exit(), Some(ExitCode::NeedsOperator));
        assert_eq!(
            error.to_string(),
            "store_upgrade_required: ABC is format 2; run eawf store upgrade ABC"
        );
    }
    assert_eq!(fixture.ea_digests()?, before);
    Ok(())
}

#[test]
fn store_upgrade_steps_at_format_two_is_a_no_op() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(2, THIS_VERSION)?;
    let before = fixture.ea_digests()?;
    let mut log = fixture.open(FormatPolicy::BUILT)?;
    for proof in [None, Some(approval()?)] {
        let outcome = log.upgrade(proof.as_ref())?;
        assert!(
            matches!(outcome, UpgradeOutcome::Current { format: 2, .. }),
            "{outcome:?}"
        );
        assert_eq!(
            outcome.to_string(),
            "ABC is at format 2; nothing to upgrade"
        );
    }
    assert_eq!(fixture.ea_digests()?, before);
    Ok(())
}

#[test]
fn store_upgrade_steps_without_approval_write_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(2, THIS_VERSION)?;
    let before = fixture.ea_digests()?;
    let error = match fixture.open(READ_2_WRITE_3)?.upgrade(None) {
        Ok(outcome) => return Err(format!("upgraded: {outcome:?}").into()),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            StoreError::UpgradeUnapproved {
                found: 2,
                write: 3,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(error.code().exit(), Some(ExitCode::NeedsOperator));
    assert_eq!(fixture.ea_digests()?, before);
    Ok(())
}

#[test]
fn store_upgrade_steps_with_approval_append_one_header_per_stream() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(2, THIS_VERSION)?;
    let state_before = fixture.lines(STATE_FILE)?;
    let run_before = fixture.lines(JAN_FILE)?;
    let mut log = fixture.open(READ_2_WRITE_3)?;
    let outcome = log.upgrade(Some(&approval()?))?;
    assert!(
        matches!(outcome, UpgradeOutcome::Upgraded { from: 2, to: 3, .. }),
        "{outcome:?}"
    );
    for (file, before, segment) in [
        (STATE_FILE, &state_before, "2"),
        (JAN_FILE, &run_before, "2027-01"),
    ] {
        let after = fixture.lines(file)?;
        assert_eq!(after.len(), before.len() + 1, "{file}");
        assert_eq!(&after[..before.len()], before.as_slice(), "{file}");
        let Some(open) = segment_open(&after[before.len()])? else {
            return Err(format!("{file}: the new line is no segment.open").into());
        };
        assert_eq!((open.format, open.segment.as_str()), (3, segment), "{file}");
    }
    let summary = verify_chain(&fixture.repo)?;
    assert_eq!(summary.state_lines, 3);
    assert_eq!(summary.run_lines, 3);
    // Writes work again, and the store now reads as format 3.
    log.append(task(2)?)?;
    log.append(run(2)?)?;
    drop(log);
    fixture.open(READ_2_WRITE_3)?.append(task(3)?)?;
    let refused = fixture.open(FormatPolicy::BUILT);
    assert!(
        matches!(&refused, Err(StoreError::FormatNewer(refusal)) if refusal.found == 3),
        "{refused:?}"
    );
    verify_chain(&fixture.repo)?;
    Ok(())
}

#[test]
fn store_upgrade_steps_open_the_run_file_of_a_new_month() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.store_at(2, THIS_VERSION)?;
    fixture.clock.set_millis(FEB_1_MS);
    let mut log = fixture.open(READ_2_WRITE_3)?;
    log.upgrade(Some(&approval()?))?;
    let feb = fixture.lines(FEB_FILE)?;
    assert_eq!(feb.len(), 1);
    let open = segment_open(&feb[0])?.ok_or("no segment.open")?;
    assert_eq!((open.format, open.segment.as_str()), (3, "2027-02"));
    assert_eq!(verify_chain(&fixture.repo)?.run_lines, 3);
    Ok(())
}

#[test]
fn format_constants_store_written_before_the_wider_run_status_still_opens() -> TestResult {
    // A run file as a build before the wider `run.status` wrote it: the
    // status line carries only `run` and `status`.
    let fixture = Fixture::new()?;
    let header = concat!(
        r#"{"seq":0,"prev":null,"at":"2027-01-14T09:12:40.118Z","kind":"segment.open","#,
        r#""actor":"hub","repo":"ABC","data":{"stream":"run","segment":"2027-01","#,
        r#""prev_segment_head":null,"format":2,"#,
        r#""writer":{"version":"0.1.0-dev.3","instance":"dev"}}}"#
    );
    let hex: String = Sha256::digest(header.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let status = format!(
        concat!(
            r#"{{"seq":1,"prev":"sha256:{}","at":"2027-01-14T09:12:40.118Z","kind":"run.status","#,
            r#""actor":"hub","repo":"ABC","data":{{"run":"RUN-00000001","status":"RUNNING"}}}}"#
        ),
        hex
    );
    fs::create_dir_all(fixture.log_dir()?)?;
    fs::write(
        fixture.log_dir()?.join(JAN_FILE),
        format!("{header}\n{status}\n"),
    )?;
    assert_eq!(verify_chain(&fixture.repo)?.run_lines, 2);

    let line = Record::parse_line(&status)?;
    let narrow = RunStatusSet::moved("RUN-00000001".parse()?, RunStatus::Running, None);
    assert_eq!(line.payload, Payload::Inline(Body::RunStatus(narrow)));

    let mut log = fixture.open(FormatPolicy::BUILT)?;
    log.append(run(2)?)?;
    drop(log);
    let lines = fixture.lines(JAN_FILE)?;
    assert_eq!(lines[..2], [header.to_owned(), status]);
    assert_eq!(verify_chain(&fixture.repo)?.run_lines, 3);
    Ok(())
}
