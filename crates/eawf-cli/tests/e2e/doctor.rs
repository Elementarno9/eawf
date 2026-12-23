//! `eawf doctor` over a temporary repository: every check of the Doctor
//! table listed by name, one check selected with `--check`, the seal and
//! log-chain checks passing a sound store and failing a real defect, the
//! backup warning that leaves the exit status 0, and the repository the
//! store checks read.

use std::cell::Cell;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::process::command;
use eawf_layout::{Class, CommittedWriter, Instance, Repo, RuntimeKind};
use eawf_model::keys::{Digest, MilestoneKey, ProjectCode, RunKey, TaskKey};
use eawf_model::seal::{Seal, Version};
use eawf_model::status::{RunStatus, TaskStatus};
use eawf_store::committed::write_seal;
use eawf_store::log::{Clock, Log, NewRecord};
use eawf_store::record::{
    Body, MilestoneSealed, Payload, Record, RunStatusSet, TaskStatusSet, WriterInfo,
};
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Every check of spec 08's Doctor table, in its order, with the store
/// integrity row as the five checks specs 02 and 19 name and spec 12's
/// folder permissions check last.
const TABLE: [&str; 18] = [
    "hub.supervision",
    "plugin.version",
    "hooks",
    "claude.statusline",
    "rules.budget",
    "memory.writers",
    "config",
    "registry",
    "seals",
    "log-chain",
    "backup",
    "key_collision",
    "evidence-digest",
    "branch.currency",
    "worktrees",
    "leftovers",
    "disk-use",
    "modes",
];

/// The seal example of spec 02, in its pretty form.
const SEAL: &str = r#"{
 "format": 2,
 "milestone": "MLS-0012",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "met"]]}
 ],
 "approvals": [
  {"kind": "plan", "ref": "PRV-0031", "choice": "approve", "at": "2027-01-14T09:12:40Z", "by": "operator:OP-0001"}
 ],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
}
"#;

/// 2027-01-31T23:59:59.999Z, the last millisecond of January.
const JAN_END_MS: u64 = 1_801_439_999_999;
/// 2027-02-01T00:00:00.000Z.
const FEB_1_MS: u64 = 1_801_440_000_000;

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

/// A managed repository in a temporary folder, and a hub home of its own
/// where no hub runs.
struct Fixture {
    _dir: TempDir,
    home: TempDir,
    repo: Repo,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        fs::create_dir_all(repo.decisions().parent().ok_or("no state folder")?)?;
        Ok(Self {
            _dir: dir,
            home: tempfile::tempdir()?,
            repo,
        })
    }

    /// A repository holding one seal, written by `ship open`, and a local
    /// `state` stream that holds no `milestone.sealed` record for it, as
    /// on a machine that did not seal it.
    fn sealed() -> Result<Self, Box<dyn Error>> {
        let fixture = Self::new()?;
        write_seal(
            &fixture.repo,
            &Seal::parse(SEAL).map_err(|e| e.message)?,
            &CommittedWriter::ship_open(),
        )?;
        let mut log = Log::open(&fixture.repo, project()?, writer()?, |_| ())?;
        log.append(task(141)?)?;
        Ok(fixture)
    }

    fn log_file(&self, name: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?.join(name))
    }

    /// Runs `eawf` with `args` in the repository, against the fixture's
    /// own hub home.
    fn eawf(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(command(env!("CARGO_BIN_EXE_eawf"))
            .args(args)
            .current_dir(&self.repo.main_root)
            .env("EAWF_ROOT", &self.repo.main_root)
            .env("EAWF_HOME", self.home.path())
            .env_remove("EAWF_INSTANCE")
            .output()?)
    }

    /// Runs `eawf doctor --json` with `args` and returns its exit status
    /// and its checks.
    fn doctor(&self, args: &[&str]) -> Result<(Option<i32>, Vec<Value>), Box<dyn Error>> {
        let mut words = vec!["doctor", "--json"];
        words.extend_from_slice(args);
        checks_of(&self.eawf(&words)?)
    }
}

/// Runs `eawf` with `args` in `dir`, with `EAWF_ROOT` unset, against a
/// fresh hub home where no hub runs.
fn eawf_in(dir: &Path, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    let home = tempfile::tempdir()?;
    Ok(command(env!("CARGO_BIN_EXE_eawf"))
        .args(args)
        .current_dir(dir)
        .env_remove("EAWF_ROOT")
        .env("EAWF_HOME", home.path())
        .env_remove("EAWF_INSTANCE")
        .output()?)
}

/// Returns the exit status and the checks of an `eawf doctor --json` run.
fn checks_of(output: &Output) -> Result<(Option<i32>, Vec<Value>), Box<dyn Error>> {
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(document["operation"], "doctor", "{document}");
    let checks = document["result"]["checks"]
        .as_array()
        .ok_or_else(|| format!("no checks: {document}"))?
        .clone();
    Ok((output.status.code(), checks))
}

/// Returns the message of the refusal an `eawf doctor --json` run prints
/// when a check fails: one envelope with exit 1 and no code, naming the
/// failed checks in its message.
fn failure_of(output: &Output) -> Result<String, Box<dyn Error>> {
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(document["status"], "refused", "{document}");
    assert_eq!(document["operation"], "doctor", "{document}");
    assert_eq!(document["exit_code"], 1, "{document}");
    assert_eq!(document["exit_name"], "USER_ERROR", "{document}");
    assert_eq!(document["errors"], Value::Array(Vec::new()), "{document}");
    assert_eq!(output.status.code(), Some(1));
    let message = document["message"]
        .as_str()
        .ok_or_else(|| format!("no message: {document}"))?;
    Ok(message.to_owned())
}

/// Every folder and file of a tree: its relative path and, for a file,
/// its text.
type Tree = Vec<(PathBuf, Option<String>)>;

/// Returns the [`Tree`] under `root`.
fn snapshot(root: &Path) -> Result<Tree, Box<dyn Error>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let rel = path.strip_prefix(root)?.to_path_buf();
            if path.is_dir() {
                found.push((rel, None));
                pending.push(path);
            } else {
                found.push((rel, Some(fs::read_to_string(&path)?)));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Returns the first error code and the exit status of a refused
/// `eawf doctor --json` run.
fn refusal_of(output: &Output) -> Result<(Value, Option<i32>), Box<dyn Error>> {
    let document: Value = serde_json::from_slice(&output.stdout)?;
    Ok((document["errors"][0]["code"].clone(), output.status.code()))
}

fn project() -> Result<ProjectCode, Box<dyn Error>> {
    Ok("ABC".parse()?)
}

fn writer() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>()?,
        instance: Instance::parse("default")?,
    })
}

fn task(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "agent".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("ABC-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::Running,
            request: None,
        }),
    })
}

fn run(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet::moved(
            format!("RUN-{number:08}").parse::<RunKey>()?,
            RunStatus::Running,
            None,
        )),
    })
}

/// A digest no line or file of the fixtures has.
fn foreign_digest() -> String {
    format!("sha256:{}", "ab".repeat(32))
}

fn names(checks: &[Value]) -> Vec<&str> {
    checks
        .iter()
        .filter_map(|check| check["name"].as_str())
        .collect()
}

/// Returns the one check `checks` holds, failing on any other count.
fn only(checks: &[Value]) -> Result<&Value, Box<dyn Error>> {
    match checks {
        [check] => Ok(check),
        _ => Err(format!("expected one check: {checks:?}").into()),
    }
}

#[test]
fn doctor_checks_list_every_table_check_by_name() -> TestResult {
    let fixture = Fixture::sealed()?;
    let (code, checks) = fixture.doctor(&[])?;
    assert_eq!(names(&checks), TABLE);
    assert_eq!(code, Some(0), "{checks:?}");
    for check in &checks {
        let name = check["name"].as_str();
        if name == Some("backup") {
            assert_eq!(check["status"], "warn", "{check}");
        } else if matches!(name, Some("seals" | "log-chain" | "key_collision")) {
            assert_eq!(check["status"], "pass", "{check}");
        } else if name == Some("hub.supervision") {
            // The fixture's own hub home runs no hub.
            assert_eq!(check["status"], "skip", "{check}");
            assert_eq!(check["message"], "the hub is not running");
        } else if cfg!(windows) && name == Some("modes") {
            // No hub resolved the fixture, so its folders inherit the
            // temporary folder's access list instead of the owner-only one.
            assert_eq!(check["status"], "warn", "{check}");
            assert_eq!(check["remediation"], "run eawf doctor --fix", "{check}");
        } else {
            assert_eq!(check["status"], "skip", "{check}");
            assert_eq!(check["message"], format!("not built in {VERSION}"));
        }
    }
    Ok(())
}

#[test]
fn doctor_checks_select_seals_by_name_on_a_sealed_repository() -> TestResult {
    let fixture = Fixture::sealed()?;
    let (code, checks) = fixture.doctor(&["--check", "seals"])?;
    let check = only(&checks)?;
    assert_eq!(check["name"], "seals");
    assert_eq!(check["status"], "pass", "{check}");
    assert_eq!(
        check["message"],
        "seals checked: 1; seal record not on this machine for MLS-0012"
    );
    assert_eq!(code, Some(0));
    Ok(())
}

#[test]
fn doctor_checks_refuse_an_unknown_check_name() -> TestResult {
    let fixture = Fixture::sealed()?;
    let output = fixture.eawf(&["doctor", "--check", "nope"])?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("hint: "), "{stderr}");

    let output = fixture.eawf(&["doctor", "--check", "nope", "--json"])?;
    assert_eq!(output.status.code(), Some(1));
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(document["errors"][0]["code"], "usage_error", "{document}");
    assert_eq!(document["errors"][0]["entity_ref"], "nope", "{document}");
    Ok(())
}

#[test]
fn doctor_checks_fail_seals_when_a_seal_differs_from_its_sealed_record() -> TestResult {
    let fixture = Fixture::sealed()?;
    let mut log = Log::open(&fixture.repo, project()?, writer()?, |_| ())?;
    log.append(NewRecord {
        actor: "hub".to_owned(),
        body: Body::MilestoneSealed(MilestoneSealed {
            milestone: "MLS-0012".parse::<MilestoneKey>()?,
            seal_sha256: foreign_digest().parse::<Digest>()?,
            log_seq: 1,
        }),
    })?;
    drop(log);

    let message = failure_of(&fixture.eawf(&["doctor", "--json", "--check", "seals"])?)?;
    assert!(message.contains("seals"), "{message}");
    assert!(message.contains("MLS-0012"), "{message}");
    assert!(message.contains("restore "), "{message}");

    let output = fixture.eawf(&["doctor", "--check", "seals"])?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("fail seals: "), "{stdout}");
    assert!(stdout.contains("hint: restore "), "{stdout}");
    Ok(())
}

#[test]
fn doctor_log_chain_passes_a_state_log_whose_torn_line_a_restart_cut() -> TestResult {
    let fixture = Fixture::new()?;
    let mut log = Log::open(&fixture.repo, project()?, writer()?, |_| ())?;
    for number in 1..=3 {
        log.append(task(number)?)?;
    }
    drop(log);
    let state = fixture.log_file("state.jsonl")?;
    let whole = fs::read(&state)?;
    let body = whole.strip_suffix(b"\n").ok_or("no newline")?;
    let last_start = body
        .iter()
        .rposition(|byte| *byte == b'\n')
        .ok_or("one line")?
        + 1;
    // Cut the last line mid-record, as a crash during its write leaves it.
    let torn = last_start + (whole.len() - last_start) / 2;
    fs::write(&state, &whole[..torn])?;

    // The hub's writer recovers the store when it starts.
    drop(Log::open(&fixture.repo, project()?, writer()?, |_| ())?);
    assert_eq!(fs::read(&state)?, whole[..last_start]);

    let (code, checks) = fixture.doctor(&["--check", "log-chain"])?;
    let check = only(&checks)?;
    assert_eq!(check["name"], "log-chain");
    assert_eq!(check["status"], "pass", "{check}");
    assert_eq!(code, Some(0));
    Ok(())
}

#[test]
fn doctor_log_chain_follows_a_run_stream_across_months_and_fails_a_changed_prev() -> TestResult {
    let fixture = Fixture::new()?;
    let clock = FakeClock(Rc::new(Cell::new(UNIX_EPOCH)));
    clock.set_millis(JAN_END_MS);
    let mut log = Log::with_clock(&fixture.repo, project()?, writer()?, clock.clone(), |_| ())?;
    log.append(run(1)?)?;
    clock.set_millis(FEB_1_MS);
    log.append(run(2)?)?;
    drop(log);

    let february = fixture.log_file("run-2027-02.jsonl")?;
    let text = fs::read_to_string(&february)?;
    let header = text.lines().next().ok_or("empty file")?;
    let record = Record::parse_line(header)?;
    let Payload::Inline(Body::SegmentOpen(open)) = &record.payload else {
        return Err(format!("not a segment.open: {header}").into());
    };
    let prev = record.prev.clone().ok_or("no prev")?;
    assert_eq!(Some(&prev), open.prev_segment_head.as_ref());

    let (code, checks) = fixture.doctor(&["--check", "log-chain"])?;
    assert_eq!(only(&checks)?["status"], "pass", "{checks:?}");
    assert_eq!(code, Some(0));

    // The envelope's prev comes before data, so the first match is it.
    let changed = text.replacen(prev.as_str(), &foreign_digest(), 1);
    assert!(changed.contains(prev.as_str()), "prev_segment_head kept");
    fs::write(&february, changed)?;
    let message = failure_of(&fixture.eawf(&["doctor", "--json", "--check", "log-chain"])?)?;
    assert!(message.contains("log-chain"), "{message}");
    assert!(message.contains("run-2027-02.jsonl"), "{message}");
    Ok(())
}

#[test]
fn doctor_checks_warn_backup_without_an_export_and_exit_0() -> TestResult {
    let fixture = Fixture::sealed()?;
    let (code, checks) = fixture.doctor(&["--check", "backup"])?;
    let check = only(&checks)?;
    assert_eq!(check["name"], "backup");
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(
        check["message"],
        "plan and criterion text never exported; the export verb is planned for 0.1.0-dev.6"
    );
    assert_eq!(code, Some(0));

    let output = fixture.eawf(&["doctor", "--check", "backup"])?;
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(
        stdout,
        "warn backup: plan and criterion text never exported; the export verb is planned for 0.1.0-dev.6\n"
    );
    Ok(())
}

#[test]
fn doctor_checks_pass_key_collision_with_no_refused_import() -> TestResult {
    let fixture = Fixture::sealed()?;
    let (code, checks) = fixture.doctor(&["--check", "key_collision"])?;
    let check = only(&checks)?;
    assert_eq!(check["name"], "key_collision");
    assert_eq!(check["status"], "pass", "{check}");
    assert_eq!(
        check["message"],
        "no key_collision import refusal on this machine"
    );
    assert_eq!(code, Some(0));
    Ok(())
}

#[test]
fn doctor_checks_exit_1_when_a_check_fails_beside_a_warning() -> TestResult {
    let fixture = Fixture::sealed()?;
    let mut log = Log::open(&fixture.repo, project()?, writer()?, |_| ())?;
    log.append(NewRecord {
        actor: "hub".to_owned(),
        body: Body::MilestoneSealed(MilestoneSealed {
            milestone: "MLS-0012".parse::<MilestoneKey>()?,
            seal_sha256: foreign_digest().parse::<Digest>()?,
            log_seq: 1,
        }),
    })?;
    drop(log);

    // The refusal names the failed check, not the warning beside it.
    let message = failure_of(&fixture.eawf(&["doctor", "--json"])?)?;
    assert!(message.contains("seals"), "{message}");
    assert!(!message.contains("backup"), "{message}");

    let output = fixture.eawf(&["doctor"])?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("warn backup: "), "{stdout}");
    assert!(stdout.contains("fail seals: "), "{stdout}");
    Ok(())
}

#[test]
fn doctor_checks_read_the_repository_w_names() -> TestResult {
    let fixture = Fixture::sealed()?;
    let elsewhere = tempfile::tempdir()?;
    let root = fixture.repo.main_root.to_str().ok_or("non-UTF-8 path")?;
    let output = eawf_in(
        elsewhere.path(),
        &["-w", root, "doctor", "--json", "--check", "seals"],
    )?;
    let (code, checks) = checks_of(&output)?;
    let check = only(&checks)?;
    assert_eq!(check["status"], "pass", "{check}");
    assert_eq!(
        check["message"],
        "seals checked: 1; seal record not on this machine for MLS-0012"
    );
    assert_eq!(code, Some(0));
    Ok(())
}

#[test]
fn doctor_checks_refuse_the_store_checks_outside_a_managed_tree() -> TestResult {
    let legacy = tempfile::tempdir()?;
    fs::create_dir_all(legacy.path().join(".ea").join("generations"))?;
    let output = eawf_in(legacy.path(), &["doctor", "--json", "--check", "seals"])?;
    assert_eq!(
        refusal_of(&output)?,
        (Value::from("store_upgrade_required"), Some(6))
    );

    let unmanaged = tempfile::tempdir()?;
    let output = eawf_in(
        unmanaged.path(),
        &["doctor", "--json", "--check", "log-chain"],
    )?;
    assert_eq!(
        refusal_of(&output)?,
        (Value::from("repo_not_registered"), Some(1))
    );

    // A check that reads no store runs anywhere.
    let (code, checks) = checks_of(&eawf_in(
        unmanaged.path(),
        &["doctor", "--json", "--check", "hooks"],
    )?)?;
    assert_eq!(only(&checks)?["status"], "skip", "{checks:?}");
    assert_eq!(code, Some(0));
    Ok(())
}

#[test]
fn doctor_checks_leave_the_tree_unchanged_without_a_local_log() -> TestResult {
    let fixture = Fixture::new()?;
    write_seal(
        &fixture.repo,
        &Seal::parse(SEAL).map_err(|e| e.message)?,
        &CommittedWriter::ship_open(),
    )?;
    let before = snapshot(&fixture.repo.main_root)?;
    let (code, checks) = fixture.doctor(&[])?;
    assert_eq!(code, Some(0), "{checks:?}");
    for name in ["log-chain", "backup", "key_collision"] {
        let check = checks
            .iter()
            .find(|check| check["name"] == name)
            .ok_or(name)?;
        assert_eq!(check["status"], "pass", "{check}");
        assert_eq!(check["message"], "not on this machine", "{check}");
    }
    assert_eq!(snapshot(&fixture.repo.main_root)?, before);
    Ok(())
}
