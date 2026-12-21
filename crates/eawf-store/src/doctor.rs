//! The store integrity checks of `eawf doctor`: `seals`, which holds every
//! committed seal to its closed model, its file name, the newest seal's key
//! counters and the `milestone.sealed` record this machine wrote for it,
//! `log-chain`, the full chain check of both log streams, and the two
//! warnings `backup` and `key_collision`.
//!
//! The two checks that also tie the seals to a pull request, that the
//! Decision file only gained lines and that no commit after the seal
//! touches the state folder, need the pull request's base, which only
//! `eawf ship check` knows, so doctor leaves them to it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_layout::{Repo, RuntimeKind};
use eawf_model::seal::{ApprovalRef, High, Seal};
use serde::Serialize;

use crate::committed::{self, Tiers};
use crate::error::StoreError;
use crate::log::{self, STATE_FILE, run_files, sha256_hex};
use crate::record::{Body, MilestoneSealed, Payload};

/// The name of the seal check.
pub const SEALS: &str = "seals";

/// The name of the full chain check.
pub const LOG_CHAIN: &str = "log-chain";

/// The name of the check that warns when the plan and criterion text has
/// no recent export.
pub const BACKUP: &str = "backup";

/// The name of the check that warns about a recent import refused for a
/// key both machines created.
pub const KEY_COLLISION: &str = "key_collision";

/// What a store check prints when this machine holds no local log.
pub const NOT_ON_THIS_MACHINE: &str = "not on this machine";

/// What the seal check prints once when it cannot compare a seal with the
/// record of the machine that sealed it.
pub const NO_SEAL_RECORD: &str = "seal record not on this machine";

/// How one doctor check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// The check found nothing wrong, or had nothing to check here.
    Pass,
    /// The check found a defect; `eawf doctor` exits 1.
    Fail,
    /// The check found something to act on that is not a defect;
    /// `eawf doctor` still exits 0.
    Warn,
    /// This build does not run the check.
    Skip,
}

/// What one doctor check found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    /// The check's name, which `eawf doctor --check` selects.
    pub name: String,
    /// How the check ended.
    pub status: CheckStatus,
    /// What the check found, in one sentence.
    pub message: String,
    /// The next step for a failed check; `None` for any other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

impl CheckReport {
    fn pass(name: &str, message: String) -> Self {
        Self {
            name: name.to_owned(),
            status: CheckStatus::Pass,
            message,
            remediation: None,
        }
    }

    fn warn(name: &str, message: String) -> Self {
        Self {
            name: name.to_owned(),
            status: CheckStatus::Warn,
            message,
            remediation: None,
        }
    }

    fn fail(name: &str, defect: Defect) -> Self {
        Self {
            name: name.to_owned(),
            status: CheckStatus::Fail,
            message: defect.message,
            remediation: Some(defect.remediation),
        }
    }
}

/// A defect a check found, with its next step.
struct Defect {
    message: String,
    remediation: String,
}

impl Defect {
    /// A defect of the committed file at `path`, whose remedy is the copy
    /// git holds.
    fn committed(repo: &Repo, path: &Path, message: String) -> Self {
        let rel = path.strip_prefix(&repo.main_root).unwrap_or(path).display();
        Self {
            message,
            remediation: format!("restore {rel} from git; git log -p -- {rel} shows each change"),
        }
    }

    /// A defect no command repairs: the local log is append-only.
    fn log(message: String) -> Self {
        Self {
            message,
            remediation: "keep the log folder as it is and restore it from a backup; eawf rewrites no log line"
                .to_owned(),
        }
    }
}

/// Runs the seal check over the seals and the Decision file of `repo`.
///
/// It fails when a seal breaks the closed seal model or its `milestone`
/// differs from its file name, when a Decision row breaks its model, when
/// a key in any seal or Decision row is numbered above the newest seal's
/// `high` counter of its kind, and, where the local `state` stream exists,
/// when a seal file's sha256 differs from the newest `milestone.sealed`
/// record of its Milestone. Without the local `state` stream it skips
/// that comparison and says [`NO_SEAL_RECORD`]; a seal this machine holds
/// no record for, such as an imported one, is named the same way.
///
/// Returns the report of the check named [`SEALS`]; a file that cannot be
/// read fails it.
#[must_use]
pub fn seals(repo: &Repo) -> CheckReport {
    match check_seals(repo) {
        Ok(message) => CheckReport::pass(SEALS, message),
        Err(defect) => CheckReport::fail(SEALS, defect),
    }
}

/// Runs the full chain check of both log streams of `repo`, as
/// [`log::verify_chain`] does. A torn last line of a stream's newest
/// segment, which recovery cuts on the next writer start, is not a defect.
///
/// Returns the report of the check named [`LOG_CHAIN`]: a pass saying
/// [`NOT_ON_THIS_MACHINE`] when neither stream has a file, a fail naming
/// the file, segment and `seq` of the first line that breaks the chain.
#[must_use]
pub fn log_chain(repo: &Repo) -> CheckReport {
    match check_log_chain(repo) {
        Ok(message) => CheckReport::pass(LOG_CHAIN, message),
        Err(defect) => CheckReport::fail(LOG_CHAIN, defect),
    }
}

/// Runs the backup check of `repo`, which warns when no `export --all`
/// bundle holds the plan and criterion text of the local `state` stream.
///
/// This build records no export, so every machine holding the `state`
/// stream gets the warning.
///
/// Returns the report of the check named [`BACKUP`]: a pass saying
/// [`NOT_ON_THIS_MACHINE`] without the local `state` stream, else a warn.
#[must_use]
pub fn backup(repo: &Repo) -> CheckReport {
    if has_state(repo) {
        CheckReport::warn(
            BACKUP,
            "plan and criterion text never exported; run eawf export --all --out <private folder>"
                .to_owned(),
        )
    } else {
        CheckReport::pass(BACKUP, NOT_ON_THIS_MACHINE.to_owned())
    }
}

/// Runs the key collision check of `repo`, which warns when an import was
/// refused in the last 7 days for keys both machines created.
///
/// This build imports no bundle, so no such refusal is ever recorded and
/// the check passes.
///
/// Returns the report of the check named [`KEY_COLLISION`]: a pass saying
/// [`NOT_ON_THIS_MACHINE`] without the local `state` stream, else a pass
/// saying no import was refused.
#[must_use]
pub fn key_collision(repo: &Repo) -> CheckReport {
    let message = if has_state(repo) {
        "no key_collision import refusal on this machine"
    } else {
        NOT_ON_THIS_MACHINE
    };
    CheckReport::pass(KEY_COLLISION, message.to_owned())
}

/// Whether the local `state` stream exists; the log folder is not
/// created, so a check leaves a machine without a local log unchanged.
fn has_state(repo: &Repo) -> bool {
    repo.runtime_path(RuntimeKind::Log)
        .join(STATE_FILE)
        .is_file()
}

fn check_log_chain(repo: &Repo) -> Result<String, Defect> {
    let log_dir = repo.runtime_path(RuntimeKind::Log);
    if !log_dir.is_dir() {
        return Ok(NOT_ON_THIS_MACHINE.to_owned());
    }
    let has_run = !run_files(&log_dir)
        .map_err(|e| Defect::log(e.to_string()))?
        .is_empty();
    if !has_run && !has_state(repo) {
        return Ok(NOT_ON_THIS_MACHINE.to_owned());
    }
    let summary = log::verify_chain(repo).map_err(|e| Defect::log(e.to_string()))?;
    Ok(format!(
        "{} state lines and {} run lines are chained",
        summary.state_lines, summary.run_lines
    ))
}

fn check_seals(repo: &Repo) -> Result<String, Defect> {
    let has_state = has_state(repo);
    let tiers = committed::read(repo).map_err(|e| read_defect(repo, &e))?;
    check_high(repo, &tiers)?;
    let count = tiers.seals.len();
    if !has_state {
        return Ok(format!("seals checked: {count}; {NO_SEAL_RECORD}"));
    }
    let mut sealed: BTreeMap<&str, &MilestoneSealed> = BTreeMap::new();
    for record in &tiers.state {
        if let Payload::Inline(Body::MilestoneSealed(record)) = &record.payload {
            sealed.insert(record.milestone.as_str(), record);
        }
    }
    let mut unrecorded = Vec::new();
    for seal in &tiers.seals {
        let key = seal.milestone.as_str();
        let Some(record) = sealed.get(key) else {
            unrecorded.push(key);
            continue;
        };
        let path = repo.seal(key);
        let bytes = fs::read(&path)
            .map_err(|e| Defect::committed(repo, &path, StoreError::io(&path, &e).to_string()))?;
        let digest = format!("sha256:{}", sha256_hex(&bytes));
        if digest != record.seal_sha256.as_str() {
            return Err(Defect::committed(
                repo,
                &path,
                format!(
                    "seal {key} has digest {digest}, but this machine sealed it as {}",
                    record.seal_sha256
                ),
            ));
        }
    }
    if unrecorded.is_empty() {
        Ok(format!("seals checked: {count}"))
    } else {
        Ok(format!(
            "seals checked: {count}; {NO_SEAL_RECORD} for {}",
            unrecorded.join(", ")
        ))
    }
}

/// Names the file a failed read of the committed tier points at.
fn read_defect(repo: &Repo, error: &StoreError) -> Defect {
    if let StoreError::Seal { path, .. } | StoreError::Decision { path, .. } = error {
        return Defect::committed(repo, path, error.to_string());
    }
    if matches!(error, StoreError::Chain { .. }) {
        return Defect {
            message: format!("the state stream cannot be read: {error}"),
            remediation: format!("run eawf doctor --check {LOG_CHAIN}"),
        };
    }
    Defect::log(error.to_string())
}

/// The key counters of a seal's `high`.
#[derive(Debug, Clone, Copy)]
enum Counter {
    Milestone,
    Batch,
    Task,
    Plan,
    Decision,
    Question,
}

impl Counter {
    const fn limit(self, high: &High) -> u32 {
        match self {
            Self::Milestone => high.milestone,
            Self::Batch => high.batch,
            Self::Task => high.task,
            Self::Plan => high.plan,
            Self::Decision => high.decision,
            Self::Question => high.question,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Milestone => "milestone",
            Self::Batch => "batch",
            Self::Task => "task",
            Self::Plan => "plan",
            Self::Decision => "decision",
            Self::Question => "question",
        }
    }
}

/// Fails when a key in any seal or Decision row is numbered above the
/// newest seal's counter of its kind. Seals are read in Milestone key
/// order, so the newest is the last.
fn check_high(repo: &Repo, tiers: &Tiers) -> Result<(), Defect> {
    let Some(newest) = tiers.seals.last() else {
        return Ok(());
    };
    let mut found: Vec<(PathBuf, Counter, &str)> = Vec::new();
    for seal in &tiers.seals {
        let path = repo.seal(seal.milestone.as_str());
        found.extend(
            seal_keys(seal)
                .into_iter()
                .map(|(counter, key)| (path.clone(), counter, key)),
        );
    }
    let decisions = repo.decisions();
    for row in &tiers.decisions {
        found.extend(
            std::iter::once(row.key.as_str())
                .chain(row.supersedes.iter().map(|key| key.as_str()))
                .map(|key| (decisions.clone(), Counter::Decision, key)),
        );
    }
    for (path, counter, key) in found {
        let limit = counter.limit(&newest.high);
        if number(key) > u64::from(limit) {
            return Err(Defect::committed(
                repo,
                &path,
                format!(
                    "{key} is above the {} counter {limit} of the newest seal {}",
                    counter.name(),
                    newest.milestone
                ),
            ));
        }
    }
    Ok(())
}

/// Returns every key `seal` names with the counter it is numbered by.
fn seal_keys(seal: &Seal) -> Vec<(Counter, &str)> {
    let mut keys = vec![
        (Counter::Milestone, seal.milestone.as_str()),
        (Counter::Plan, seal.plan.revision.as_str()),
    ];
    keys.extend(
        seal.tasks
            .iter()
            .map(|task| (Counter::Task, task.key.as_str())),
    );
    keys.extend(seal.approvals.iter().filter_map(|row| match &row.subject {
        ApprovalRef::PlanRevision(key) => Some((Counter::Plan, key.as_str())),
        ApprovalRef::Question(key) => Some((Counter::Question, key.as_str())),
        ApprovalRef::Milestone(key) => Some((Counter::Milestone, key.as_str())),
        ApprovalRef::Version(_) => None,
    }));
    for correction in &seal.corrections {
        keys.push((Counter::Milestone, correction.milestone.as_str()));
        keys.push((Counter::Task, correction.task.as_str()));
    }
    keys.extend(
        seal.abandoned
            .iter()
            .map(|key| (Counter::Milestone, key.as_str())),
    );
    if let Some(imported) = &seal.imported {
        for (batch, tasks) in &imported.batches {
            keys.push((Counter::Batch, batch.as_str()));
            keys.extend(tasks.iter().map(|task| (Counter::Task, task.as_str())));
        }
    }
    keys
}

/// Returns the number a key ends with: every key form ends in its decimal
/// number, after `-` or, for a Decision, after `D`.
fn number(key: &str) -> u64 {
    let digits = key.len() - key.bytes().rev().take_while(u8::is_ascii_digit).count();
    key[digits..].parse().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;

    use eawf_layout::{Class, CommittedWriter, Instance, Repo, RuntimeKind};
    use eawf_model::keys::{Digest, MilestoneKey, ProjectCode, TaskKey};
    use eawf_model::seal::{Seal, Version};
    use eawf_model::status::TaskStatus;
    use tempfile::TempDir;

    use super::{
        BACKUP, CheckReport, CheckStatus, KEY_COLLISION, LOG_CHAIN, NOT_ON_THIS_MACHINE, SEALS,
        backup, key_collision, log_chain, number, seals,
    };
    use crate::committed::write_seal;
    use crate::log::{Log, NewRecord, sha256_hex};
    use crate::record::{Body, MilestoneSealed, TaskStatusSet, WriterInfo};

    type TestResult = Result<(), Box<dyn Error>>;

    const SEAL: &str = r#"{
 "format": 2,
 "milestone": "MLS-0012",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "met"]]}
 ],
 "approvals": [
  {"kind": "fork", "ref": "ACT-0044", "choice": ["b"], "added": [], "at": "2027-01-15T10:02:11Z", "by": "operator:OP-0001"}
 ],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
}
"#;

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

        /// Writes the seal `text` as `ship open` writes it.
        fn seal(&self, text: &str) -> TestResult {
            let seal = Seal::parse(text).map_err(|e| e.message)?;
            write_seal(&self.repo, &seal, &CommittedWriter::ship_open())?;
            Ok(())
        }

        /// Appends a `task.status` line and, when `digest` is given, the
        /// `milestone.sealed` record of MLS-0012 with it.
        fn log(&self, digest: Option<String>) -> TestResult {
            let writer = WriterInfo {
                version: "0.1.0-dev.1".parse::<Version>()?,
                instance: Instance::parse("default")?,
            };
            let mut log = Log::open(&self.repo, "ABC".parse::<ProjectCode>()?, writer, |_| ())?;
            log.append(NewRecord {
                actor: "agent".to_owned(),
                body: Body::TaskStatus(TaskStatusSet {
                    task: "ABC-0141".parse::<TaskKey>()?,
                    status: TaskStatus::Running,
                    request: None,
                }),
            })?;
            if let Some(digest) = digest {
                log.append(NewRecord {
                    actor: "hub".to_owned(),
                    body: Body::MilestoneSealed(MilestoneSealed {
                        milestone: "MLS-0012".parse::<MilestoneKey>()?,
                        seal_sha256: digest.parse::<Digest>()?,
                        log_seq: 1,
                    }),
                })?;
            }
            Ok(())
        }

        fn seal_digest(&self) -> Result<String, Box<dyn Error>> {
            let bytes = fs::read(self.repo.seal("MLS-0012"))?;
            Ok(format!("sha256:{}", sha256_hex(&bytes)))
        }
    }

    fn assert_fails(report: &CheckReport, name: &str, part: &str) {
        assert_eq!(report.name, name);
        assert_eq!(report.status, CheckStatus::Fail, "{report:?}");
        assert!(report.message.contains(part), "{report:?}");
        assert!(report.remediation.is_some(), "{report:?}");
    }

    #[test]
    fn seals_pass_a_seal_whose_bytes_match_its_sealed_record() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.seal(SEAL)?;
        fixture.log(Some(fixture.seal_digest()?))?;
        let report = seals(&fixture.repo);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(report.message, "seals checked: 1");
        assert_eq!(report.remediation, None);
        Ok(())
    }

    #[test]
    fn seals_fail_a_seal_edited_after_this_machine_sealed_it() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.seal(SEAL)?;
        fixture.log(Some(fixture.seal_digest()?))?;
        let path = fixture.repo.seal("MLS-0012");
        let text = fs::read_to_string(&path)?;
        // The edit keeps the closed model, so only the record catches it.
        let edited = text.replacen("\"met\"]]", "\"unmet\"]]", 1);
        assert_ne!(edited, text);
        fs::write(&path, edited)?;
        assert_fails(&seals(&fixture.repo), SEALS, "seal MLS-0012 has digest");
        Ok(())
    }

    #[test]
    fn seals_skip_the_record_comparison_without_a_local_log() -> TestResult {
        let fixture = Fixture::new()?;
        let report = seals(&fixture.repo);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(
            report.message,
            "seals checked: 0; seal record not on this machine"
        );
        fixture.seal(SEAL)?;
        let report = seals(&fixture.repo);
        assert_eq!(
            report.message,
            "seals checked: 1; seal record not on this machine"
        );
        Ok(())
    }

    #[test]
    fn seals_fail_a_key_above_the_newest_seal_counter() -> TestResult {
        let fixture = Fixture::new()?;
        // The highest key of each kind passes; one above it fails.
        fixture.seal(&SEAL.replace("ACT-0044", "ACT-0045"))?;
        assert_fails(
            &seals(&fixture.repo),
            SEALS,
            "ACT-0045 is above the question counter 44",
        );
        let fixture = Fixture::new()?;
        fixture.seal(SEAL)?;
        assert_eq!(seals(&fixture.repo).status, CheckStatus::Pass);
        Ok(())
    }

    #[test]
    fn seals_fail_a_seal_whose_file_name_names_another_milestone() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.seal(SEAL)?;
        fs::rename(fixture.repo.seal("MLS-0012"), fixture.repo.seal("MLS-0011"))?;
        assert_fails(&seals(&fixture.repo), SEALS, "differs from the file name");
        Ok(())
    }

    #[test]
    fn seals_fail_a_seal_that_breaks_the_closed_model() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.seal(SEAL)?;
        let path = fixture.repo.seal("MLS-0012");
        let text = fs::read_to_string(&path)?;
        fs::write(
            &path,
            text.replacen("\"format\"", "\"extra\": 1,\n \"format\"", 1),
        )?;
        assert_fails(&seals(&fixture.repo), SEALS, "MLS-0012.json");
        Ok(())
    }

    #[test]
    fn log_chain_passes_without_a_local_log() -> TestResult {
        let fixture = Fixture::new()?;
        let report = log_chain(&fixture.repo);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(report.message, NOT_ON_THIS_MACHINE);
        Ok(())
    }

    #[test]
    fn log_chain_fails_a_state_line_edited_in_place() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.log(Some(format!("sha256:{}", "ab".repeat(32))))?;
        let report = log_chain(&fixture.repo);
        assert_eq!(report.message, "3 state lines and 0 run lines are chained");
        let path = fixture.repo.runtime(RuntimeKind::Log)?.join("state.jsonl");
        let text = fs::read_to_string(&path)?;
        fs::write(&path, text.replacen("\"agent\"", "\"other\"", 1))?;
        assert_fails(&log_chain(&fixture.repo), LOG_CHAIN, "state.jsonl");
        Ok(())
    }

    #[test]
    fn backup_warns_with_a_local_state_stream_and_no_export() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.log(None)?;
        let report = backup(&fixture.repo);
        assert_eq!(report.name, BACKUP);
        assert_eq!(report.status, CheckStatus::Warn, "{report:?}");
        assert_eq!(
            report.message,
            "plan and criterion text never exported; run eawf export --all --out <private folder>"
        );
        assert_eq!(report.remediation, None);
        Ok(())
    }

    #[test]
    fn backup_passes_without_a_local_log() -> TestResult {
        let fixture = Fixture::new()?;
        let report = backup(&fixture.repo);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(report.message, NOT_ON_THIS_MACHINE);
        Ok(())
    }

    #[test]
    fn key_collision_passes_with_no_refused_import() -> TestResult {
        let fixture = Fixture::new()?;
        let report = key_collision(&fixture.repo);
        assert_eq!(report.name, KEY_COLLISION);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(report.message, NOT_ON_THIS_MACHINE);
        fixture.log(None)?;
        let report = key_collision(&fixture.repo);
        assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        assert_eq!(
            report.message,
            "no key_collision import refusal on this machine"
        );
        Ok(())
    }

    #[test]
    fn store_checks_create_nothing_without_a_local_log() -> TestResult {
        let fixture = Fixture::new()?;
        for report in [
            seals(&fixture.repo),
            log_chain(&fixture.repo),
            backup(&fixture.repo),
            key_collision(&fixture.repo),
        ] {
            assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
        }
        let created: Vec<_> = fs::read_dir(&fixture.repo.main_root)?.collect();
        assert!(created.is_empty(), "{created:?}");
        Ok(())
    }

    #[test]
    fn number_reads_the_digits_every_key_form_ends_with() {
        assert_eq!(number("ABC-0141"), 141);
        assert_eq!(number("AB1-0002"), 2);
        assert_eq!(number("MLS-0000"), 0);
        assert_eq!(number("D17"), 17);
        assert_eq!(number("D99999999999999999999999"), u64::MAX);
    }
}
