//! The audit of a Batch: is each declared criterion met by the landed work.
//!
//! The auditor reads and reports; the hub decides. A criterion the report
//! leaves out, calls unmet or calls met although its gate failed is an open
//! finding whatever else the report says, so no report turns work that is not
//! proved into a pass.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use eawf_config::model::Provider as RouteProvider;
use eawf_git::GitError;
use eawf_git::worktree::{self, TaskWorktree, WorktreeError};
use eawf_jail::activity::Activity;
use eawf_jail::policy::JailPolicy;
use eawf_jail::{Backend, Confinement};
use eawf_layout::{LocalKind, evidence_file_name};
use eawf_model::error::ErrorCode;
use eawf_model::finding::{
    AuditFinding, AuditVerdict, Finding, FindingDisposition, FindingKind, FindingLens,
    FindingSeverity,
};
use eawf_model::keys::{BatchKey, CriterionKey, KeyError, ProjectCode, RunKey, TaskKey};
use eawf_model::kind::{DeclaredKind, TaskKind};
use eawf_model::rows::{RepoPath, TaskCriterion, TaskRow};
use eawf_model::run::{RunBinding, RunRecord};
use eawf_model::seal::Outcome;
use eawf_model::status::{
    BatchStatus, Lifecycle, MilestoneStatus, PlanRevisionStatus, RunStatus, TaskStatus,
};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::log::{NewRecord, sha256_hex};
use eawf_store::record::{
    AuditedRef, BatchStep, BatchStepDone, Body, EntityCreated, EntityRow, FailedGate,
    FindingRecorded, LandedRef, ObjectId, Provider, RequestStamp, Verdict,
};
use serde_json::json;
use tokio::sync::oneshot;

use crate::index::{EntityKind, Index, RunsLoaded};
use crate::jail::gates::{GATE_LIMIT, GateError, GateSettings, Proof, file_not_run, run_gates};
use crate::jail::review::Opened;
use crate::journal;
use crate::notice::{self, Cause};
use crate::ops::dispatch::{
    Hold, NoStart, Shut, audit_hold, gate_folders, next_run, remedied, run_status, runs_of,
    start_audit,
};
use crate::recovery::reason;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::scheduler::{fix, queue};
use crate::server::Hub;
use crate::worker::packet::{self, AuditDiff, AuditGate, AuditTask, Jail, TooLarge};
use crate::worker::supervise::{Channels, LoginLost, Review, Start};
use crate::worker::task_status::task_status;

/// The operation that creates an auditor Run.
pub(crate) const AUDIT: &str = "batch.audit";

/// The operation that creates the DRAFT Task of a minor finding.
const BACKLOG: &str = "batch.audit.backlog";

/// The actor of every record an audit writes.
const HUB_ACTOR: &str = "hub";

/// How many auditor Runs one audit starts at most.
const ATTEMPTS: usize = 2;

/// How often one audit moves to another login at most.
const MOVES: usize = 3;

/// How many files of a Batch git prints the difference of: more do not fit in
/// what the auditor is told.
const DIFFS_MAX: usize = 200;

/// How much of a file is looked at for a zero byte, which makes it a binary
/// one, as git does.
const BINARY_LOOK: u64 = 8_000;

/// How often a cancel is looked for while the gates of an audit run.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// The `run.error` code of an auditor Run that did not start.
const NOT_STARTED: &str = "audit_not_started";

/// The `run.error` code of an auditor Run whose gates gave no result.
const GATES_NOT_RUN: &str = "gates_not_run";

/// The `run.error` code of an auditor Run whose Batch was no longer at work.
const MOVED_ON: &str = "audit_moved_on";

/// The most bytes the failed gates take in the `audited` step, well below
/// what one record of the run stream may have.
const FAILED_MAX: usize = 2 << 10;

/// The longest summary of an auditor that is read, in bytes.
const SUMMARY_MAX: usize = 256 << 10;

/// The most bytes of evidence one finding keeps, well below the size at which
/// the log moves a record out of the reach of the index.
const EVIDENCE_MAX: usize = 4 << 10;

/// The most paths one finding keeps.
const PATHS_MAX: usize = 50;

/// The longest path one finding keeps, in bytes.
const PATH_MAX: usize = 1 << 10;

/// The most findings of one round, as an id numbers them with two digits.
const FINDINGS_MAX: usize = 99;

/// One Task of the audited Batch, as far as the verdict goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditedTask {
    /// The Task.
    pub key: TaskKey,
    /// Its declared criteria.
    pub criteria: Vec<TaskCriterion>,
    /// The ids of its gates that failed on the audited commit.
    pub failed: Vec<String>,
}

/// Why the summary of an auditor is no verdict.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unreadable {
    /// It is larger than the hub reads.
    #[error("the auditor's summary has {bytes} bytes and may have {SUMMARY_MAX}")]
    TooLong {
        /// Its size.
        bytes: usize,
    },
    /// It is not exactly one JSON object of the audit form.
    #[error("the auditor's summary is not one JSON object of the audit form: {0}")]
    Form(String),
    /// It names a Task the Batch did not land.
    #[error("the auditor's summary names {0}, which is no Task of this audit")]
    Task(TaskKey),
    /// It names a criterion its Task does not declare.
    #[error(
        "the auditor's summary names the criterion {criterion} of {task}, which declares none such"
    )]
    Criterion {
        /// The Task.
        task: TaskKey,
        /// The criterion.
        criterion: CriterionKey,
    },
    /// It names a criterion and not whose it is.
    #[error("the auditor's summary has a finding about the criterion {0} of no Task")]
    NoTask(CriterionKey),
}

/// What the hub decided about a Batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// `pass` or `fail`.
    pub verdict: Verdict,
    /// The findings of this round, numbered, the gravest first.
    pub findings: Vec<FindingRecorded>,
}

/// Reads `summary`, the untrusted summary of an auditor's report on `tasks`.
///
/// # Errors
///
/// Returns [`Unreadable`] when it is not one JSON object of the audit form or
/// names a Task or criterion that is not under audit.
pub fn read_summary(summary: &str, tasks: &[AuditedTask]) -> Result<AuditVerdict, Unreadable> {
    if summary.len() > SUMMARY_MAX {
        return Err(Unreadable::TooLong {
            bytes: summary.len(),
        });
    }
    // An array of the two lists deserialises into the struct too.
    if !summary.trim_start().starts_with('{') {
        return Err(Unreadable::Form("it does not start with {".to_owned()));
    }
    let said: AuditVerdict =
        serde_json::from_str(summary).map_err(|error| Unreadable::Form(error.to_string()))?;
    let task_of = |key: &TaskKey| {
        tasks
            .iter()
            .find(|task| task.key == *key)
            .ok_or_else(|| Unreadable::Task(key.clone()))
    };
    let declared = |key: &TaskKey, id: &CriterionKey| {
        if task_of(key)?.criteria.iter().any(|one| one.id == *id) {
            Ok(())
        } else {
            Err(Unreadable::Criterion {
                task: key.clone(),
                criterion: id.clone(),
            })
        }
    };
    for entry in &said.criteria {
        declared(&entry.task, &entry.criterion)?;
    }
    for finding in &said.findings {
        match (&finding.task, &finding.criterion) {
            (Some(task), Some(criterion)) => declared(task, criterion)?,
            (Some(task), None) => drop(task_of(task)?),
            (None, Some(criterion)) => return Err(Unreadable::NoTask(criterion.clone())),
            (None, None) => {}
        }
    }
    Ok(said)
}

/// Decides the audit round `round` of `scope` from what the auditor `said`,
/// as [`read_summary`] read it, and from the gates that failed in `tasks`.
/// `is_held` says whether an earlier round left a finding open that is not
/// minor.
///
/// Each criterion that is not met, is left out or has a gate that failed
/// gives one blocking finding, as does a failed gate no criterion names. A
/// criterion with several entries counts as its worst one. What the auditor
/// calls an unmet criterion is blocking whatever weight it gives.
///
/// # Errors
///
/// Returns the [`KeyError`] of a finding id, which no round causes.
pub fn decide(
    scope: &Urn,
    round: NonZeroU32,
    tasks: &[AuditedTask],
    said: &AuditVerdict,
    is_held: bool,
) -> Result<Decided, KeyError> {
    let mut found: Vec<AuditFinding> = Vec::new();
    for task in tasks {
        for criterion in &task.criteria {
            found.extend(unproved(task, criterion, said));
        }
        found.extend(
            task.failed
                .iter()
                .filter(|gate| !task.criteria.iter().any(|one| one.gate_ids.contains(gate)))
                .map(|gate| AuditFinding {
                    task: Some(task.key.clone()),
                    criterion: None,
                    kind: FindingKind::Defect,
                    severity: FindingSeverity::Blocking,
                    paths: Vec::new(),
                    evidence: format!("the gate {gate} failed"),
                }),
        );
    }
    for finding in &said.findings {
        let is_unmet = finding.kind == FindingKind::UnmetCriterion;
        // The finding made above holds what this one says.
        let is_told = is_unmet
            && finding.criterion.is_some()
            && found.iter().any(|one| {
                one.kind == finding.kind
                    && one.task == finding.task
                    && one.criterion == finding.criterion
            });
        if is_told {
            continue;
        }
        let mut finding = finding.clone();
        if is_unmet {
            finding.severity = FindingSeverity::Blocking;
        }
        if !found.contains(&finding) {
            found.push(finding);
        }
    }
    found.sort_by_key(|finding| match finding.severity {
        FindingSeverity::Blocking => 0,
        FindingSeverity::Major => 1,
        FindingSeverity::Minor => 2,
    });
    let fails = is_held
        || found
            .iter()
            .any(|one| one.severity != FindingSeverity::Minor);
    let findings = folded(found)
        .into_iter()
        .zip(1..)
        .map(|(finding, number)| recorded(scope, round, number, finding))
        .collect::<Result<_, _>>()?;
    Ok(Decided {
        verdict: if fails { Verdict::Fail } else { Verdict::Pass },
        findings,
    })
}

/// The blocking finding of `criterion` of `task`; `None` when the auditor
/// `said` it is met and every gate it names passed.
fn unproved(
    task: &AuditedTask,
    criterion: &TaskCriterion,
    said: &AuditVerdict,
) -> Option<AuditFinding> {
    let mut reasons: Vec<String> = task
        .failed
        .iter()
        .filter(|gate| criterion.gate_ids.contains(gate))
        .map(|gate| format!("its gate {gate} failed"))
        .collect();
    let mut entries = said
        .criteria
        .iter()
        .filter(|entry| entry.task == task.key && entry.criterion == criterion.id)
        .peekable();
    if entries.peek().is_none() {
        reasons.push("the auditor gave it no outcome".to_owned());
    }
    for entry in entries {
        let outcome = match entry.outcome {
            Outcome::Met => continue,
            Outcome::Unmet => "the auditor calls it unmet",
            Outcome::NotAttempted => "the auditor did not check it",
        };
        reasons.push(match &entry.evidence {
            Some(evidence) => format!("{outcome}: {evidence}"),
            None => outcome.to_owned(),
        });
    }
    if reasons.is_empty() {
        return None;
    }
    let mut paths: Vec<RepoPath> = Vec::new();
    for finding in &said.findings {
        if finding.kind == FindingKind::UnmetCriterion
            && finding.task.as_ref() == Some(&task.key)
            && finding.criterion.as_ref() == Some(&criterion.id)
        {
            paths.extend(finding.paths.iter().cloned());
            reasons.push(finding.evidence.clone());
        }
    }
    Some(AuditFinding {
        task: Some(task.key.clone()),
        criterion: Some(criterion.id.clone()),
        kind: FindingKind::UnmetCriterion,
        severity: FindingSeverity::Blocking,
        paths,
        evidence: reasons.join("; "),
    })
}

/// Makes `found`, the gravest first, fit the ids of one round: those past the
/// last id become one finding with the weight of the gravest of them.
fn folded(mut found: Vec<AuditFinding>) -> Vec<AuditFinding> {
    if found.len() <= FINDINGS_MAX {
        return found;
    }
    let rest = found.split_off(FINDINGS_MAX - 1);
    let severity = rest
        .first()
        .map_or(FindingSeverity::Blocking, |finding| finding.severity);
    let told: Vec<String> = rest
        .iter()
        .map(|finding| {
            let about = match (&finding.task, &finding.criterion) {
                (Some(task), Some(criterion)) => format!("{task} {criterion}"),
                (Some(task), None) => task.to_string(),
                (None, _) => "the Batch".to_owned(),
            };
            format!("{about}: {}", finding.evidence)
        })
        .collect();
    found.push(AuditFinding {
        task: None,
        criterion: None,
        kind: FindingKind::Defect,
        severity,
        paths: rest.iter().flat_map(|one| one.paths.clone()).collect(),
        evidence: format!("{} further findings: {}", rest.len(), told.join("; ")),
    });
    found
}

/// The record of `finding`, number `number` of the round `round` of `scope`.
///
/// # Errors
///
/// Returns the [`KeyError`] of its id.
fn recorded(
    scope: &Urn,
    round: NonZeroU32,
    number: usize,
    finding: AuditFinding,
) -> Result<FindingRecorded, KeyError> {
    Ok(FindingRecorded {
        scope_ref: scope.clone(),
        task: finding.task,
        finding: Finding {
            id: format!("R{round}-{number:02}").parse()?,
            lens: FindingLens::Audit,
            criterion_id: finding.criterion,
            rule_id: None,
            kind: finding.kind,
            severity: finding.severity,
            paths: finding
                .paths
                .iter()
                .map(RepoPath::as_str)
                .filter(|path| path.len() <= PATH_MAX)
                .take(PATHS_MAX)
                .map(str::to_owned)
                .collect(),
            evidence: shortened(&finding.evidence),
            disposition: match finding.severity {
                FindingSeverity::Minor => FindingDisposition::Deferred,
                FindingSeverity::Blocking | FindingSeverity::Major => FindingDisposition::Open,
            },
            fix_commit_tree: None,
        },
    })
}

/// `text`, cut to [`EVIDENCE_MAX`] bytes with a note of how many are missing.
fn shortened(text: &str) -> String {
    if text.len() <= EVIDENCE_MAX {
        return text.to_owned();
    }
    let kept = &text[..text.floor_char_boundary(EVIDENCE_MAX)];
    format!("{kept} [{} bytes left out]", text.len() - kept.len())
}

/// Why an audit came to no verdict. None of them is a pass.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    /// The Batch has no Task that was not dropped or cancelled.
    #[error("{0} has no Task to audit")]
    NoTask(BatchKey),
    /// The Batch or its Milestone is not ACTIVE.
    #[error("{0} is not audited: it or its Milestone is not ACTIVE")]
    NotActive(BatchKey),
    /// A Task of the Batch has not landed yet.
    #[error("{batch} is not audited yet: {task} has not landed")]
    NotLanded {
        /// The Batch.
        batch: BatchKey,
        /// The Task.
        task: TaskKey,
    },
    /// The hub does not know what an audit needs.
    #[error("{batch} cannot be audited: the hub has no {what}")]
    Unknown {
        /// The Batch.
        batch: BatchKey,
        /// What is missing.
        what: &'static str,
    },
    /// The worktree of the audit cannot be made, or it was changed during
    /// the audit, in which nothing may write there.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    /// The files the Batch changed cannot be listed.
    #[error("the files of the Batch are not listed: {0}")]
    Git(#[from] GitError),
    /// The gates of a Task gave no result on the audited commit.
    #[error("the gates of {task} have no result: {error}")]
    Gates {
        /// The Task.
        task: TaskKey,
        /// Why.
        error: GateError,
    },
    /// What the auditor is told does not fit in one message.
    #[error("the audit does not fit in one message: {0}")]
    TooLarge(#[from] TooLarge),
    /// No provider can start an auditor for its login. A notice says so too.
    #[error("login_missing: no provider can audit {batch}: {why}")]
    LoginMissing {
        /// The Batch.
        batch: BatchKey,
        /// Each login and what to do about it.
        why: String,
    },
    /// No auditor Run could be created.
    #[error("no auditor Run starts: {0}")]
    NotStarted(String),
    /// The auditor Run ended before it could decide, as after a cancel.
    #[error("{0} did not come to decide")]
    NotDecided(RunKey),
    /// Auditor Runs lost their login, to a rate limit as a rule, until the audit
    /// had moved as often as it may. A notice says so too; its text is the same
    /// for a repeat.
    #[error(
        "{batch} is not audited: {runs} auditor Runs lost their login, as each was rate limited or gone; sign in the other provider, or wait until a limit is over; the audit then starts again by itself"
    )]
    OutOfMoves {
        /// The Batch.
        batch: BatchKey,
        /// How many Runs lost it.
        runs: usize,
    },
    /// Two auditor Runs in a row gave nothing the hub can read.
    #[error("audit_unreadable: two audits of {batch} gave no verdict: {why}")]
    Unreadable {
        /// The Batch.
        batch: BatchKey,
        /// What was wrong with the last one.
        why: String,
    },
    /// The log did not take a record or cannot be read.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A key or a step of the hub itself failed.
    #[error("the audit did not finish: {0}")]
    Internal(String),
}

/// Audits the round `round` of `batch`, whose Tasks all landed, at `head`,
/// the head of its Milestone branch, and records the verdict.
///
/// In a worktree of its own it runs the gates of each Task again, then one
/// auditor Run that may only read there. What the auditor reports is decided
/// by [`decide`]; each finding is recorded, each minor one also becomes a
/// DRAFT Task, and the `audited` step comes last. An auditor that crashes, hits
/// a cap or gives no readable summary is started once more. One whose login
/// cannot take it, or no longer can, leaves the audit to the other provider,
/// the one that worked on the Batch included; the `run.launch` of the auditor
/// Run names the one that did it. The caller commits nothing to the Milestone
/// branch meanwhile.
///
/// A round that was decided on `head` is answered from the log, while the Batch
/// can be audited. Audits of one Batch wait for each other, and one goes on when its caller stops waiting:
/// a cancel of its Run ends it.
///
/// # Errors
///
/// Returns [`AuditError`] when there is no verdict, with no finding and no
/// step recorded, but for a [`AuditError::Store`] of one of those records: a
/// repeat then completes them.
pub async fn audit(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    batch: &BatchKey,
    round: NonZeroU32,
    head: &ObjectId,
) -> Result<AuditedRef, AuditError> {
    let (hub, state) = (Arc::clone(hub), Arc::clone(state));
    let (batch, head) = (batch.clone(), head.clone());
    tokio::spawn(async move { audit_alone(&hub, &state, &batch, round, &head).await })
        .await
        .unwrap_or_else(|error| Err(AuditError::Internal(error.to_string())))
}

/// [`audit`], in its turn among those of one Batch.
///
/// # Errors
///
/// As [`audit`].
async fn audit_alone(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    batch: &BatchKey,
    round: NonZeroU32,
    head: &ObjectId,
) -> Result<AuditedRef, AuditError> {
    let name = format!("audit-{}", batch.as_str().to_lowercase());
    let path = state.repo().worktree(&name);
    let turn = turn(&path);
    let _turn = turn.lock().await;
    let runs = state.load_runs().await?;
    let (subject, done) = state.read(|index| {
        let subject = Subject::read(index, runs, state.project(), (batch, round, head))?;
        let done = index
            .last_audit(batch.as_str(), runs)
            .filter(|last| last.round == round.get() && last.commit == *head)
            .cloned();
        Ok::<_, AuditError>((subject, done))
    })?;
    if let Some(done) = done {
        return Ok(done);
    }
    let main = state.repo().main_root.clone();
    let tree = {
        let (main, branch, head) = (main.clone(), subject.branch.clone(), head.clone());
        blocking(move || worktree::make_audit(&main, &path, &branch, head.as_str())).await?
    };
    let heard = on_tree(hub, state, &subject, &tree).await;
    tell(state, &subject, &heard).await;
    let removed = {
        let head = head.clone();
        blocking(move || worktree::remove_audit(&main, &tree, head.as_str())).await
    };
    match removed {
        Ok(()) => {}
        // Nothing may write there, so what was heard is not trusted either.
        Err(
            error @ AuditError::Worktree(
                WorktreeError::Changed { .. } | WorktreeError::Redirected { .. },
            ),
        ) => return Err(error),
        Err(error) => {
            tracing::error!(batch = batch.as_str(), %error, "the worktree of an audit is left for the next one");
        }
    }
    record(state, &subject, heard?).await
}

/// Files the notice that no login could take the audit of `subject`, where
/// that is what was `heard` and the same text does not stand yet, and clears
/// each one that is over. An audit that ended for another reason leaves them:
/// it does not show that a login works. A failure is logged.
async fn tell(state: &RepoState, subject: &Subject, heard: &Result<Heard, AuditError>) {
    let stands = match heard {
        Ok(_) | Err(AuditError::Unreadable { .. }) => None,
        Err(error @ AuditError::LoginMissing { .. }) => Some((Cause::LoginMissing, error)),
        Err(error @ AuditError::OutOfMoves { .. }) => Some((Cause::RateLimited, error)),
        Err(_) => return,
    };
    let batch = &subject.batch;
    for cause in [Cause::LoginMissing, Cause::RateLimited] {
        let about = subject.scope.clone();
        let told = match stands {
            Some((of, error)) if of == cause => {
                let (key, text) = (notice::key(cause, Some(&about)), error.to_string());
                let is_told = state.read(|index| {
                    let notices = index.runs_loaded().map(|runs| index.notices(runs));
                    notices
                        .and_then(|notices| notices.get(&key))
                        .is_some_and(|notice| notice.text == text)
                });
                if is_told {
                    continue;
                }
                let filed = notice::file(state, cause, Some(about), text).await;
                filed.map(drop).map_err(|error| error.to_string())
            }
            _ => {
                let text = format!("this no longer keeps {batch} from its audit");
                queue::cleared(state, cause, Ok(about), text).await
            }
        };
        if let Err(error) = told {
            tracing::error!(batch = batch.as_str(), %cause, error, "the notice about the login of an audit was not written");
        }
    }
}

/// Returns the turn of the audits whose worktree is `path`.
fn turn(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static TURNS: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> =
        Mutex::new(BTreeMap::new());
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(turns.entry(path.to_path_buf()).or_default())
}

/// Runs `step` off the async threads.
///
/// # Errors
///
/// Returns the error of `step`, and [`AuditError::Internal`] when it panicked.
async fn blocking<T: Send + 'static, E: Into<AuditError> + Send + 'static>(
    step: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, AuditError> {
    match tokio::task::spawn_blocking(step).await {
        Ok(done) => done.map_err(Into::into),
        Err(error) => Err(AuditError::Internal(error.to_string())),
    }
}

/// The idempotency key of the auditor Run number `attempt` of the round `round`
/// of `batch`.
fn try_key(batch: &BatchKey, round: NonZeroU32, attempt: u32) -> String {
    format!("audit:{batch}:{round}:{attempt}")
}

/// How many auditor Runs the round `round` of `batch` has had.
pub(super) fn tries(index: &Index, runs: RunsLoaded, batch: &BatchKey, round: NonZeroU32) -> u32 {
    let made = (1..u32::MAX).find(|attempt| {
        index
            .answered(&try_key(batch, round, *attempt), runs)
            .is_none()
    });
    made.map_or(u32::MAX, |next| next - 1)
}

/// Whether the Batch of `task` still waits for an audit: it and its Milestone
/// are ACTIVE, as `state` says now.
///
/// # Errors
///
/// Returns the store's error when the run stream cannot be read.
pub(crate) async fn in_work(state: &RepoState, task: &TaskKey) -> Result<bool, StoreError> {
    let alone = state.mutating().await;
    state.load_runs_locked(&alone).await?;
    Ok(
        state.read(|index| match index.row(EntityKind::Task, task.as_str()) {
            Some(EntityRow::Task(row)) => row
                .batch
                .as_ref()
                .is_some_and(|batch| is_in_work(index, batch)),
            _ => false,
        }),
    )
}

/// [`in_work`] for the Batch `batch` of `index`.
fn is_in_work(index: &Index, batch: &BatchKey) -> bool {
    let is = |kind, key: &str, status| index.moved_status(kind, key) == Some(status);
    is(
        EntityKind::Batch,
        batch.as_str(),
        BatchStatus::Active.as_str(),
    ) && index.batch_milestone(batch.as_str()).is_some_and(|key| {
        let active = MilestoneStatus::Active.as_str();
        is(EntityKind::Milestone, key.as_str(), active)
    })
}

/// Why an auditor Run whose Batch is no longer at work does not start: the
/// code and the message of its `run.error`.
pub(crate) fn moved_on() -> (&'static str, String) {
    let message = format!(
        "{MOVED_ON}: the Batch or its Milestone was not ACTIVE any more when the auditor could start"
    );
    (MOVED_ON, message)
}

/// What one audit is about, as the log has it when it begins.
struct Subject {
    batch: BatchKey,
    round: NonZeroU32,
    head: ObjectId,
    /// The URN of the Batch, which its findings name.
    scope: Urn,
    /// The branch of its Milestone.
    branch: String,
    /// The commit before the first one of the Batch.
    from: ObjectId,
    /// Its Tasks that were not dropped or cancelled.
    tasks: Vec<TaskRow>,
    /// The Runs after which each of them conflicted with the branch, and how
    /// it landed.
    landed: Vec<(Vec<RunKey>, LandedRef)>,
    /// The provider each of them ran on last; `None` where no launch says so.
    ran: Vec<Option<Provider>>,
    /// The Task that landed last, and the last Run that worked for it.
    last: (TaskKey, RunKey),
    /// The provider that ran most of its Tasks.
    most: Option<Provider>,
    /// The findings of other rounds that are open.
    open: Vec<FindingRecorded>,
    /// The findings of earlier rounds that are marked as fixed, with no audit
    /// since that passed.
    fixed: Vec<FindingRecorded>,
    /// The commit of the audit before.
    since: Option<ObjectId>,
}

impl Subject {
    /// Reads what an audit of the round `round` of `batch` at `head` is
    /// about from the `index` of the repository `project`.
    ///
    /// # Errors
    ///
    /// Returns [`AuditError::NoTask`], [`AuditError::NotActive`],
    /// [`AuditError::NotLanded`] and [`AuditError::Unknown`].
    fn read(
        index: &Index,
        runs: RunsLoaded,
        project: &ProjectCode,
        (batch, round, head): (&BatchKey, NonZeroU32, &ObjectId),
    ) -> Result<Self, AuditError> {
        let unknown = |what| AuditError::Unknown {
            batch: batch.clone(),
            what,
        };
        let milestone = index
            .batch_milestone(batch.as_str())
            .ok_or_else(|| unknown("Milestone of it"))?;
        if !is_in_work(index, batch) {
            return Err(AuditError::NotActive(batch.clone()));
        }
        let Some(EntityRow::Milestone(row)) = index.row(EntityKind::Milestone, milestone.as_str())
        else {
            return Err(unknown("row of its Milestone"));
        };
        let branch = row.branch.clone();
        let branch = branch.ok_or_else(|| unknown("branch of its Milestone"))?;
        // Batches land one after another, so one starts where the last audit
        // of the one before it was.
        let before = index
            .milestone_batches(milestone.as_str())
            .iter()
            .take_while(|other| *other != batch)
            .filter_map(|other| index.last_audit(other.as_str(), runs))
            .last()
            .map(|audited| audited.commit.clone());
        let from = before
            .or_else(|| row.base.clone())
            .ok_or_else(|| unknown("first commit of its Milestone"))?;

        let steps = index.last_steps(batch.as_str(), runs);
        let (mut tasks, mut ways) = (Vec::new(), Vec::new());
        let mut last: Option<(&BatchStep, &TaskKey)> = None;
        let mut ran: Vec<Option<Provider>> = Vec::new();
        for key in index.batch_tasks(batch.as_str()) {
            if matches!(
                task_status(index, key, runs),
                Some(TaskStatus::Dropped | TaskStatus::Cancelled)
            ) {
                continue;
            }
            let (landed, how) = steps
                .and_then(|steps| steps.get(key.as_str()))
                .and_then(|step| match &step.step {
                    BatchStepDone::Landed(how) => Some((step, how.clone())),
                    BatchStepDone::Dispatched(_)
                    | BatchStepDone::Reported(_)
                    | BatchStepDone::Committed(_)
                    | BatchStepDone::Gated(_)
                    | BatchStepDone::Audited(_) => None,
                })
                .ok_or_else(|| AuditError::NotLanded {
                    batch: batch.clone(),
                    task: key.clone(),
                })?;
            ways.push((fix::conflicts(index, runs, key), how));
            let Some(EntityRow::Task(row)) = index.row(EntityKind::Task, key.as_str()) else {
                return Err(unknown("row of one of its Tasks"));
            };
            tasks.push((**row).clone());
            // Each time has the same form, so its text sorts.
            if last.is_none_or(|(step, _)| step.at.as_str() <= landed.at.as_str()) {
                last = Some((landed, key));
            }
            let worked = runs_of(index, runs, key);
            let launched = |(run, _): &(RunKey, _)| index.launched_on(run.as_str(), runs);
            ran.push(worked.iter().rev().find_map(launched));
        }
        let (step, last) = last.ok_or_else(|| AuditError::NoTask(batch.clone()))?;
        let worked = runs_of(index, runs, last).into_iter().next_back();
        let run = worked
            .map(|(run, _)| run)
            .or_else(|| step.run.clone())
            .ok_or_else(|| unknown("Run that worked for it"))?;
        let on = |provider| ran.iter().filter(|one| **one == Some(provider)).count();
        let (claude, codex) = (on(Provider::Claude), on(Provider::Codex));
        let most = match claude.cmp(&codex) {
            _ if claude + codex == 0 => None,
            Ordering::Less => Some(Provider::Codex),
            Ordering::Greater => Some(Provider::Claude),
            // As many of each: the one that ran last.
            Ordering::Equal => index.launched_on(run.as_str(), runs),
        };
        let scope = Urn::new(UrnTarget::Entity {
            workspace: project.clone(),
            project: project.clone(),
            repository: project.clone(),
            key: EntityKey::Batch(batch.clone()),
        })
        .map_err(|error| AuditError::Internal(error.to_string()))?;
        let open = index
            .findings(&scope)
            .iter()
            .filter(|one| is_open(one) && !is_of_round(one, round))
            .cloned()
            .collect();
        let passed = index
            .audit_log(runs)
            .iter()
            .filter(|audit| audit.batch == *batch && audit.passed && audit.round < round.get())
            .map(|audit| audit.round)
            .max();
        let fixed = index
            .findings(&scope)
            .iter()
            .filter(|one| {
                one.finding.lens == FindingLens::Audit
                    && one.finding.disposition == FindingDisposition::Fixed
                    && round_of(one).is_some_and(|of| of < round.get() && Some(of) > passed)
            })
            .cloned()
            .collect();
        let since = index
            .last_audit(batch.as_str(), runs)
            .filter(|last| last.round < round.get())
            .map(|last| last.commit.clone());
        Ok(Self {
            batch: batch.clone(),
            round,
            head: head.clone(),
            scope,
            branch,
            from,
            tasks,
            landed: ways,
            ran,
            last: (last.clone(), run),
            most,
            open,
            fixed,
            since,
        })
    }
}

/// Whether `found` is a finding of an audit that holds its Batch.
pub(super) fn is_open(found: &FindingRecorded) -> bool {
    let finding = &found.finding;
    finding.lens == FindingLens::Audit
        && finding.disposition == FindingDisposition::Open
        && finding.severity != FindingSeverity::Minor
}

/// Whether `found` has an id of the round `round`.
fn is_of_round(found: &FindingRecorded, round: NonZeroU32) -> bool {
    round_of(found) == Some(round.get())
}

/// The round that the id of `found` names.
fn round_of(found: &FindingRecorded) -> Option<u32> {
    let id = found.finding.id.as_str().strip_prefix('R')?;
    id.split_once('-')?.0.parse().ok()
}

/// What one audit came to, before it is decided.
struct Heard {
    /// The auditor Run that gave it.
    run: RunKey,
    /// The Tasks with the gates that failed.
    tasks: Vec<AuditedTask>,
    /// What the auditor said.
    said: AuditVerdict,
}

/// Runs the gates of `subject` in `tree`, then its auditor.
///
/// # Errors
///
/// As [`audit`]; no Run is left that has not ended.
async fn on_tree(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    subject: &Subject,
    tree: &TaskWorktree,
) -> Result<Heard, AuditError> {
    let tools = subject
        .tasks
        .iter()
        .zip(&subject.ran)
        .map(|(row, ran)| tools(hub, state, row, *ran))
        .collect::<Result<Vec<_>, _>>()?;
    let (changed, deleted, diffs, since, left_out) = {
        let (path, head) = (tree.path.clone(), subject.head.clone());
        let (from, since) = (subject.from.clone(), subject.since.clone());
        let keys = subject.tasks.iter().map(|row| row.key.clone());
        let landed: Vec<_> = keys.zip(subject.landed.clone()).collect();
        blocking(move || {
            let changed = changed_files(&path, &[], &from, &head)?;
            let deleted = changed_files(&path, &["--diff-filter=D"], &from, &head)?;
            let diffs = diffs(&path, &from, &head, &changed)?;
            let since = since.map(|since| changed_files(&path, &[], &since, &head));
            let left_out = landed
                .iter()
                .map(|(key, (conflicts, how))| {
                    let landed = (how.onto.as_str(), how.sha.as_str());
                    worktree::left_out(&path, key, conflicts, landed)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, GitError>((changed, deleted, diffs, since.transpose()?, left_out))
        })
        .await?
    };
    // The gates run under the key of the first auditor Run, which waits for
    // them, so a cancel of it ends them too.
    let mut shut: Vec<Shut> = Vec::new();
    let mut first = Some(Begun::open(hub, state, subject, tree, &shut).await?);
    let mut proved = Vec::new();
    if let Some(begun) = &mut first {
        for (row, tools) in subject.tasks.iter().zip(tools) {
            proved.push(gates(hub, state, subject, tree, (row, tools), begun).await?);
        }
    }
    let tasks: Vec<AuditedTask> = proved
        .iter()
        .zip(&subject.tasks)
        .map(|(gates, row)| AuditedTask {
            key: row.key.clone(),
            criteria: row.criteria.clone(),
            failed: gates
                .iter()
                .filter(|gate| !gate.passed)
                .map(|gate| gate.id.clone())
                .collect(),
        })
        .collect();
    let told: Vec<AuditTask<'_>> = subject
        .tasks
        .iter()
        .zip(proved)
        .zip(left_out)
        .map(|((row, gates), (kept, paths))| AuditTask {
            row,
            gates,
            kept,
            left_out: paths
                .iter()
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect(),
        })
        .collect();

    let (mut attempts, mut moves) = (0, 0);
    loop {
        let mut begun = match first.take() {
            Some(begun) => begun,
            None => Begun::open(hub, state, subject, tree, &shut).await?,
        };
        let provider = begun.start.route.provider;
        let binding = RunBinding::Task(subject.last.0.clone());
        let policy = JailPolicy::compile(begun.start.profile, begun.start.activity, &binding);
        let text = packet::audit(&packet::Audit {
            batch: &subject.batch,
            round: subject.round,
            range: (&subject.from, &subject.head),
            tasks: &told,
            changed: &changed,
            deleted: &deleted,
            diffs: &diffs,
            open: &subject.open,
            fixed: &subject.fixed,
            since: since.as_deref(),
            jail: (hub.workers.confinement == Confinement::Jail).then(|| Jail {
                policy: &policy,
                backend: Backend::for_host(),
                provider: match begun.start.route.provider {
                    RouteProvider::Claude => eawf_jail::provider::Provider::Claude,
                    RouteProvider::Codex => eawf_jail::provider::Provider::Codex,
                },
                granted: &begun.start.egress.granted,
                git_remote: &begun.start.egress.git_remote,
            }),
        });
        match text {
            Ok(text) => begun.start.prompt = text,
            Err(error) => {
                begun.end(NOT_STARTED, error.to_string(), None).await;
                return Err(error.into());
            }
        }
        let (run, answer) = begun.heard().await;
        let why = match answer {
            Answer::Cancelled => return Err(AuditError::NotDecided(run)),
            Answer::Lost(lost) => {
                if moves == MOVES {
                    return Err(AuditError::OutOfMoves {
                        batch: subject.batch.clone(),
                        runs: moves + 1,
                    });
                }
                moves += 1;
                let why = match lost {
                    LoginLost::Limited => None,
                    LoginLost::Gone(why) => Some(remedied(provider, &why)),
                };
                shut.push(Shut { provider, why });
                continue;
            }
            Answer::Ended(None) => format!("{run} ended with no report that says pass"),
            Answer::Ended(Some(summary)) => match read_summary(&summary, &tasks) {
                Ok(said) => return Ok(Heard { run, tasks, said }),
                Err(unreadable) => format!("{run}: {unreadable}"),
            },
        };
        attempts += 1;
        if attempts == ATTEMPTS {
            return Err(AuditError::Unreadable {
                batch: subject.batch.clone(),
                why,
            });
        }
    }
}

/// Returns the tool folders the gates of `row` get, those of the provider
/// `ran` that ran it last. With no such provider known, they are those of each
/// one that can start here.
///
/// # Errors
///
/// Returns [`AuditError::NotStarted`] when they are not known, as a gate that
/// needs them would fail for it.
fn tools(
    hub: &Hub,
    state: &RepoState,
    row: &TaskRow,
    ran: Option<Provider>,
) -> Result<Vec<PathBuf>, AuditError> {
    if row.gates.is_empty() {
        return Ok(Vec::new());
    }
    let of = |provider| {
        gate_folders(hub, state, &row.key, provider).map_err(|refusal| {
            let why = reason(NoStart::Refused(refusal));
            AuditError::NotStarted(format!(
                "the tools of the gates of {} are not known: {why}",
                row.key
            ))
        })
    };
    match ran {
        Some(Provider::Claude) => of(RouteProvider::Claude),
        Some(Provider::Codex) => of(RouteProvider::Codex),
        None => match (of(RouteProvider::Claude), of(RouteProvider::Codex)) {
            (Ok(claude), Ok(codex)) => Ok([claude, codex].concat()),
            (Ok(one), Err(_)) | (Err(_), Ok(one)) => Ok(one),
            (Err(error), Err(_)) => Err(error),
        },
    }
}

/// Lists the files that differ between the commits `from` and `to`, read in
/// the worktree `tree`, as far as the option `filter` of `git diff` selects
/// them; a renamed file is listed under both names.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list them.
fn changed_files(
    tree: &Path,
    filter: &[&str],
    from: &ObjectId,
    to: &ObjectId,
) -> Result<Vec<String>, GitError> {
    let options = [filter, &["--name-only", "-z"]].concat();
    Ok(diff(tree, &options, from, to, &[])?
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

/// What git prints as the difference of each of the first [`DIFFS_MAX`] of
/// the files `changed` between the commits `from` and `to`, read in the
/// worktree `tree`. One whose name is no UTF-8 has none, and a binary file has
/// none.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot print one.
fn diffs(
    tree: &Path,
    from: &ObjectId,
    to: &ObjectId,
    changed: &[String],
) -> Result<Vec<AuditDiff>, GitError> {
    let of = |path: &String| {
        // A folder took the place of the file, and is not meant. Git would take
        // a submodule for a folder too, so only then the folder is left out.
        let inside = format!("{path}/");
        let is_folder = changed.iter().any(|other| other.starts_with(&inside));
        let mut specs = vec![format!(":(top,literal){path}")];
        if is_folder {
            specs.push(format!(":(top,exclude,literal){inside}"));
        }
        let text = difference(tree, from, to, (path, &specs))?;
        // A packet holds no more of it.
        let kept = text.len().min(packet::PACKET_MAX);
        Ok(AuditDiff {
            path: path.clone(),
            text: String::from_utf8_lossy(&text[..kept]).into_owned(),
            bytes: text.len(),
        })
    };
    changed.iter().take(DIFFS_MAX).map(of).collect()
}

/// What git prints as the difference of the file `path`, which the pathspecs
/// `specs` select, between the commits `from` and `to`, read in the worktree
/// `tree`; nothing for a binary file.
///
/// The attributes git reads are those of the audited commit, which can call
/// any file binary. So what the file holds decides, and not they.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot print it.
fn difference(
    tree: &Path,
    from: &ObjectId,
    to: &ObjectId,
    (path, specs): (&str, &[String]),
) -> Result<Vec<u8>, GitError> {
    let mut text = diff(tree, &[], from, to, specs)?;
    // Every line of a file has a sign or a space before it.
    let is_withheld = text
        .split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"Binary files "));
    if is_withheld {
        // As text, a large binary file can take git longer than it may.
        if is_binary(&tree.join(path)) {
            return Ok(Vec::new());
        }
        text = diff(tree, &["--text"], from, to, specs).unwrap_or_else(|error| {
            tracing::warn!(path, %error, "the auditor gets no difference of a file");
            Vec::new()
        });
    }
    if text.contains(&0) {
        text.clear();
    }
    Ok(text)
}

/// Whether `file` is a file with a zero byte near its start; not when that
/// cannot be read.
fn is_binary(file: &Path) -> bool {
    let mut start = Vec::new();
    std::fs::symlink_metadata(file).is_ok_and(|found| found.is_file())
        && std::fs::File::open(file)
            .and_then(|file| file.take(BINARY_LOOK).read_to_end(&mut start))
            .is_ok()
        && start.contains(&0)
}

/// Runs `git diff` with `options` between the commits `from` and `to` in the
/// worktree `tree`, on what the pathspecs `specs` select, and returns what it
/// printed, in one form whatever the configuration asks for.
///
/// # Errors
///
/// Returns [`GitError`] when it fails.
fn diff(
    tree: &Path,
    options: &[&str],
    from: &ObjectId,
    to: &ObjectId,
    specs: &[String],
) -> Result<Vec<u8>, GitError> {
    let mut args = vec![
        "diff",
        "--no-renames",
        "--no-color",
        "--unified=3",
        "--inter-hunk-context=0",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    args.extend(options);
    args.extend([from.as_str(), to.as_str(), "--"]);
    args.extend(specs.iter().map(String::as_str));
    let output = eawf_git::closed(tree, &args, eawf_git::CALL_LIMIT)?;
    if !output.status.success() {
        return Err(GitError::Failed {
            command: args.join(" "),
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output.stdout)
}

/// Runs the gates of `row` in `tree` at the audited commit with the tool
/// folders `tools`, under the key of the Run `begun`, whose cancel ends them.
///
/// # Errors
///
/// Returns [`AuditError::Gates`] when they have no result; the Run is ended
/// then and a notice says why, but for a cancel.
async fn gates(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    subject: &Subject,
    tree: &TaskWorktree,
    (row, tools): (&TaskRow, Vec<PathBuf>),
    begun: &mut Begun,
) -> Result<Vec<AuditGate>, AuditError> {
    let run = begun.opened.run.clone();
    let proof = Proof {
        task: row.key.clone(),
        run: run.clone(),
        commit: subject.head.clone(),
        tree: tree.clone(),
        settings: GateSettings {
            // What the gates of the Task itself ran with.
            activity: Activity::for_task(row.kind),
            profile: begun.start.profile,
            egress: begun.start.egress.clone(),
            folders: tools,
        },
        limit: GATE_LIMIT,
    };
    let ran = {
        let controls = &mut begun.channels.controls;
        let cancelled = async {
            loop {
                if let Some(stamp) = controls.take_cancel() {
                    return stamp;
                }
                tokio::time::sleep(CANCEL_POLL).await;
            }
        };
        run_gates(&hub.workers, state, &proof, cancelled).await
    };
    let gated = match ran {
        Ok(gated) => gated,
        Err(error) => {
            if let GateError::Cancelled { request } = &error {
                let text = "the Run was cancelled before the gates of its audit ended";
                begun.end(NOT_STARTED, text.to_owned(), Some(request)).await;
            } else {
                let text = file_not_run(state, &proof, &error).await;
                begun.end(GATES_NOT_RUN, text, None).await;
            }
            return Err(AuditError::Gates {
                task: row.key.clone(),
                error,
            });
        }
    };
    match outputs(state, &run, row, &gated.failed).await {
        Ok(told) => Ok(told),
        Err(why) => {
            begun.end(GATES_NOT_RUN, why.clone(), None).await;
            Err(AuditError::Internal(why))
        }
    }
}

/// Returns what the auditor is told of the gates of `row`, which ran under the
/// key `run` and of which those in `failed` failed, with the output of these.
///
/// # Errors
///
/// Returns why an output cannot be read.
async fn outputs(
    state: &RepoState,
    run: &RunKey,
    row: &TaskRow,
    failed: &[String],
) -> Result<Vec<AuditGate>, String> {
    let main = &state.repo().main_root;
    let folder = state.repo().local(LocalKind::Evidence);
    let folder = folder.map_err(|error| error.to_string())?;
    let folder = folder.join(run.as_str()).join(row.key.as_str());
    let mut told = Vec::new();
    for gate in &row.gates {
        let file = folder.join(evidence_file_name(&gate.id, sha256_hex));
        let passed = !failed.contains(&gate.id);
        let steps = file.strip_prefix(main).unwrap_or(&file).iter();
        let steps: Vec<_> = steps.map(|step| step.to_string_lossy()).collect();
        let output = if passed {
            None
        } else {
            let read = tokio::fs::read(&file)
                .await
                .map_err(|error| format!("the output of {} is not read: {error}", gate.id))?;
            Some(String::from_utf8_lossy(&read).into_owned())
        };
        told.push(AuditGate {
            id: gate.id.clone(),
            passed,
            evidence: steps.join("/"),
            output,
        });
    }
    Ok(told)
}

/// An auditor Run that was created and not handed to the scheduler yet.
/// Dropping it cancels the Run unless it ended.
struct Begun {
    start: Start,
    channels: Channels,
    opened: Opened,
    /// Why its login failed it, if it did.
    lost: Arc<OnceLock<LoginLost>>,
    /// Gives the summary of its report.
    answer: oneshot::Receiver<Option<String>>,
}

/// What came of an auditor Run.
enum Answer {
    /// It ran and gave this summary, or no report.
    Ended(Option<String>),
    /// Its login could not take it.
    Lost(LoginLost),
    /// It did not come to decide for another reason.
    Cancelled,
}

impl Begun {
    /// Creates the next auditor Run of `subject`, which reads `tree`, after
    /// the providers in `shut` lost theirs.
    ///
    /// # Errors
    ///
    /// Returns [`AuditError::LoginMissing`] when a login keeps every provider
    /// from it, [`AuditError::NotStarted`] when no route takes the Run,
    /// [`AuditError::Internal`] when no Run key is left and
    /// [`AuditError::Store`] when its record is not written.
    async fn open(
        hub: &Arc<Hub>,
        state: &Arc<RepoState>,
        subject: &Subject,
        tree: &TaskWorktree,
        shut: &[Shut],
    ) -> Result<Self, AuditError> {
        let (summary, answer) = oneshot::channel();
        let lost = Arc::new(OnceLock::new());
        let (task, of) = &subject.last;
        let review = Review {
            of: of.clone(),
            tree: Some(tree.clone()),
            greeted: Arc::default(),
            waits: false,
            lost: Arc::clone(&lost),
            summary,
        };
        let alone = state.mutating().await;
        let runs = state.load_runs_locked(&alone).await?;
        let (run, key) = state.read(|index| {
            let run = next_run(index, runs)
                .map_err(|refusal| AuditError::Internal(format!("{refusal:?}")))?;
            let made = tries(index, runs, &subject.batch, subject.round);
            let key = try_key(&subject.batch, subject.round, made.saturating_add(1));
            Ok::<_, AuditError>((run, key))
        })?;
        let other_than = subject.most.map(|most| match most {
            Provider::Claude => RouteProvider::Claude,
            Provider::Codex => RouteProvider::Codex,
        });
        let start = start_audit(
            hub,
            state,
            run.clone(),
            (&subject.batch, task),
            other_than,
            shut,
            review,
        )
        .await
        .map_err(|no_start| {
            if let NoStart::Refused(Refusal::Domain(error)) = &no_start
                && error.code == ErrorCode::LoginMissing
            {
                return AuditError::LoginMissing {
                    batch: subject.batch.clone(),
                    why: error.message.clone(),
                };
            }
            AuditError::NotStarted(reason(no_start))
        })?;
        let request = json!({
            "batch": subject.batch, "round": subject.round, "commit": subject.head,
        });
        let created = EntityCreated {
            request: RequestStamp::new(AUDIT, &key, &request)?,
            entity: EntityRow::Run(RunRecord {
                key: run.clone(),
                binding: RunBinding::Task(task.clone()),
                status: RunStatus::Queued,
                exit_class: None,
                salvaged: false,
                retry_of: None,
                interrupted_cause: None,
                worktree_disposition: None,
            }),
        };
        write(state, Body::EntityCreated(created)).await?;
        Ok(Self {
            lost,
            start,
            channels: hub.workers.register(&run, state.project()),
            opened: Opened {
                hub: Arc::clone(hub),
                state: Arc::clone(state),
                run,
            },
            answer,
        })
    }

    /// Ends the Run, which never started, for the reason `code` and `text`
    /// give, or for the cancel `stamp`. A failure is logged: the next start of
    /// the hub ends the Run then.
    async fn end(&mut self, code: &str, text: String, stamp: Option<&RequestStamp>) {
        let Opened { hub, state, run } = &self.opened;
        match queue::end_unstarted(hub, state, run, code, text, stamp).await {
            Ok(status) => {
                self.channels.status.send_replace(status);
            }
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the auditor Run was not ended");
            }
        }
    }

    /// Queues the Run and waits for its end. One whose login is held before it
    /// started is cancelled, unless it was routed to wait for a rate limit.
    ///
    /// Returns its key and what came of it.
    async fn heard(self) -> (RunKey, Answer) {
        let Self {
            start,
            channels,
            opened,
            lost,
            mut answer,
        } = self;
        let run = opened.run.clone();
        let (hub, state) = (Arc::clone(&opened.hub), Arc::clone(&opened.state));
        let (provider, auth) = (start.route.provider, start.auth);
        let waits = start.review.as_ref().is_some_and(|review| review.waits);
        let mut pauses = hub.scheduler.logins.subscribe();
        // A Run that is refused for now stays queued and starts later.
        let submitted = hub
            .scheduler
            .submit(&hub, Arc::clone(&state), start, channels);
        if let Err(refusal) = submitted.await {
            tracing::info!(
                run = run.as_str(),
                ?refusal,
                "the auditor Run waits for admission"
            );
        }
        let mut opened = Some(opened);
        let ended = loop {
            let is_held = opened.is_some()
                && match audit_hold(&hub, provider, auth) {
                    Some(Hold::Limited(_)) => !waits,
                    Some(Hold::Expired) => true,
                    None => false,
                }
                && is_queued(&state, &run).await;
            if is_held {
                // Dropped, it cancels the Run.
                opened = None;
            }
            tokio::select! {
                ended = &mut answer => break ended,
                changed = pauses.changed(), if opened.is_some() => {
                    if changed.is_err() {
                        break answer.await;
                    }
                }
            }
        };
        let answer = match (ended, lost.get()) {
            (Ok(summary), _) => Answer::Ended(summary),
            (Err(_), Some(lost)) => Answer::Lost(lost.clone()),
            (Err(_), None) if opened.is_none() => Answer::Lost(LoginLost::Limited),
            (Err(_), None) => Answer::Cancelled,
        };
        (run, answer)
    }
}

/// Whether the Run `run` waits for admission; not when that cannot be read.
async fn is_queued(state: &RepoState, run: &RunKey) -> bool {
    let Ok(runs) = state.load_runs().await else {
        return false;
    };
    state.read(|index| run_status(index, run, runs)) == Some(RunStatus::Queued)
}

/// Decides what was `heard` of `subject` and records it: the DRAFT Tasks of
/// its minor findings, the findings, then the `audited` step. Each record
/// that an earlier call wrote already is left out.
///
/// # Errors
///
/// Returns [`AuditError::Store`] when a record is not written.
async fn record(
    state: &RepoState,
    subject: &Subject,
    heard: Heard,
) -> Result<AuditedRef, AuditError> {
    let Heard { run, tasks, said } = heard;
    let decided = decide(
        &subject.scope,
        subject.round,
        &tasks,
        &said,
        !subject.open.is_empty(),
    )
    .map_err(|error| AuditError::Internal(error.to_string()))?;
    for found in &decided.findings {
        if found.finding.severity == FindingSeverity::Minor {
            put_off(state, &subject.batch, found).await?;
        }
    }
    let held = state.read(|index| index.findings(&subject.scope).to_vec());
    for found in &decided.findings {
        if !held.contains(found) {
            write(state, Body::FindingRecorded(Box::new(found.clone()))).await?;
        }
    }
    // An audit of this round that did not come to its step left these, and
    // this one does not find them.
    for mut stale in held {
        let is_found = |one: &FindingRecorded| one.finding.id == stale.finding.id;
        if is_open(&stale)
            && is_of_round(&stale, subject.round)
            && !decided.findings.iter().any(is_found)
        {
            stale.finding.disposition = FindingDisposition::Rebutted;
            write(state, Body::FindingRecorded(Box::new(stale))).await?;
        }
    }
    let audited = AuditedRef {
        audit_run: run.clone(),
        verdict: decided.verdict,
        round: subject.round.get(),
        commit: subject.head.clone(),
        failed: failed_gates(&tasks),
    };
    let step = BatchStepDone::Audited(audited.clone());
    journal::append(state, subject.batch.clone(), None, Some(run), step).await?;
    Ok(audited)
}

/// The gates that failed in `tasks`, as many as one record of the log holds.
fn failed_gates(tasks: &[AuditedTask]) -> Vec<FailedGate> {
    let mut bytes = 0;
    tasks
        .iter()
        .flat_map(|task| task.failed.iter().map(move |gate| (task, gate)))
        .map(|(task, gate)| FailedGate {
            task: task.key.clone(),
            gate: gate.clone(),
        })
        .take_while(|failed| {
            bytes += serde_json::to_string(failed).map_or(FAILED_MAX, |text| text.len() + 1);
            bytes <= FAILED_MAX
        })
        .collect()
}

/// The key of the next Task the hub makes in the repository `project`.
///
/// # Errors
///
/// Returns the [`KeyError`] of a number past the last one.
pub(super) fn next_task(index: &Index, project: &ProjectCode) -> Result<TaskKey, KeyError> {
    let prefix = format!("{project}-");
    // A plan that can still be applied has keys no Task has yet, and it
    // would take a Task with one of them for its own.
    let planned = index
        .plans()
        .filter(|(_, status)| match status {
            PlanRevisionStatus::Draft
            | PlanRevisionStatus::Validated
            | PlanRevisionStatus::Approved => true,
            PlanRevisionStatus::Applied
            | PlanRevisionStatus::Rejected
            | PlanRevisionStatus::Superseded => false,
        })
        .flat_map(|(plan, _)| &plan.body.tasks)
        .map(|task| task.urn.key().as_str());
    let highest = index
        .tasks()
        .map(|(key, _)| key)
        .chain(planned)
        .filter_map(|key| key.strip_prefix(&prefix)?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    format!("{prefix}{:04}", highest.saturating_add(1)).parse()
}

/// Creates the DRAFT Task of the finding `found` of `batch`, which is not
/// fixed in the Batch, unless one was created for the same finding.
///
/// # Errors
///
/// Returns [`AuditError::Store`] when it is not written and
/// [`AuditError::Internal`] when no Task key is left.
pub(super) async fn put_off(
    state: &RepoState,
    batch: &BatchKey,
    found: &FindingRecorded,
) -> Result<(), AuditError> {
    let finding = &found.finding;
    let mut intent = format!(
        "The audit of {batch} found this as {}:\n\n{}",
        finding.id, finding.evidence
    );
    if !finding.paths.is_empty() {
        intent.push_str(&format!("\n\nPaths: {}", finding.paths.join(", ")));
    }
    let digest = sha256_hex(intent.as_bytes());
    let key = format!("audit-backlog:{batch}:{}:{digest}", finding.id);
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    let task = state.read(|index| {
        if index.answered(&key, runs).is_some() {
            return None;
        }
        Some(next_task(index, state.project()))
    });
    let Some(task) = task else {
        return Ok(());
    };
    let row = TaskRow {
        key: task.map_err(|error| AuditError::Internal(format!("no Task key is left: {error}")))?,
        title: format!("Fix the finding {} of {batch}", finding.id),
        kind: DeclaredKind::Kind(TaskKind::Fix),
        intent,
        criteria: Vec::new(),
        write_claims: Vec::new(),
        effort_bucket: None,
        batch: None,
        depends_on: Vec::new(),
        gates: Vec::new(),
        exclusive: false,
        status: TaskStatus::Draft,
    };
    let created = EntityCreated {
        request: RequestStamp::new(
            BACKLOG,
            &key,
            &json!({"batch": batch, "finding": finding.id}),
        )?,
        entity: EntityRow::Task(Box::new(row)),
    };
    Ok(write(state, Body::EntityCreated(created)).await?)
}

/// Writes `body` as the hub and waits until the index holds it.
///
/// # Errors
///
/// Returns the store's refusal.
async fn write(state: &RepoState, body: Body) -> Result<(), StoreError> {
    let record = NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body,
    };
    state.submit(record)?.await.map(drop)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::num::NonZeroU32;

    use eawf_model::finding::{FindingDisposition, FindingKind, FindingSeverity};
    use eawf_model::rows::TaskCriterion;
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::log::STATE_BODY_CAP;
    use eawf_store::record::Verdict;
    use serde_json::{Value, json};

    use super::{
        AuditedTask, Decided, EVIDENCE_MAX, FINDINGS_MAX, SUMMARY_MAX, Unreadable, decide,
        read_summary,
    };

    type TestResult = Result<(), Box<dyn Error>>;

    fn scope() -> Result<Urn, Box<dyn Error>> {
        Ok(Urn::new(UrnTarget::Entity {
            workspace: "ABC".parse()?,
            project: "ABC".parse()?,
            repository: "ABC".parse()?,
            key: EntityKey::Batch("BAT-0001".parse()?),
        })?)
    }

    fn task(key: &str, criteria: &[&str], failed: &[&str]) -> Result<AuditedTask, Box<dyn Error>> {
        Ok(AuditedTask {
            key: key.parse()?,
            criteria: criteria
                .iter()
                .map(|id| {
                    Ok(TaskCriterion {
                        id: id.parse()?,
                        text: "it works".to_owned(),
                        gate_ids: vec![format!("gate-{id}")],
                    })
                })
                .collect::<Result<_, Box<dyn Error>>>()?,
            failed: failed.iter().map(ToString::to_string).collect(),
        })
    }

    /// Two Tasks that both declare a criterion `c1`, with every gate passed.
    fn tasks() -> Result<Vec<AuditedTask>, Box<dyn Error>> {
        Ok(vec![
            task("ABC-0001", &["c1", "c2"], &[])?,
            task("ABC-0002", &["c1"], &[])?,
        ])
    }

    fn entry(task: &str, criterion: &str, outcome: &str) -> Value {
        json!({"task": task, "criterion": criterion, "outcome": outcome, "evidence": "exit 0"})
    }

    /// A summary that calls every criterion of [`tasks`] met.
    fn all_met() -> Value {
        json!({
            "criteria": [
                entry("ABC-0001", "c1", "met"),
                entry("ABC-0001", "c2", "met"),
                entry("ABC-0002", "c1", "met"),
            ],
            "findings": [],
        })
    }

    fn finding(kind: &str, severity: &str) -> Value {
        json!({
            "task": "ABC-0001", "criterion": null, "kind": kind, "severity": severity,
            "paths": ["src/a.rs"], "evidence": "src/a.rs:1",
        })
    }

    fn judged(tasks: &[AuditedTask], summary: &Value) -> Result<Decided, Box<dyn Error>> {
        let said = read_summary(&summary.to_string(), tasks)?;
        Ok(decide(&scope()?, NonZeroU32::MIN, tasks, &said, false)?)
    }

    /// The id, Task, criterion, kind and severity of each finding.
    fn told(decided: &Decided) -> Vec<(&str, &str, &str, FindingKind, FindingSeverity)> {
        decided
            .findings
            .iter()
            .map(|one| {
                (
                    one.finding.id.as_str(),
                    one.task.as_ref().map_or("-", |task| task.as_str()),
                    one.finding
                        .criterion_id
                        .as_ref()
                        .map_or("-", |id| id.as_str()),
                    one.finding.kind,
                    one.finding.severity,
                )
            })
            .collect()
    }

    const UNMET: FindingKind = FindingKind::UnmetCriterion;
    const BLOCKING: FindingSeverity = FindingSeverity::Blocking;

    #[test]
    fn audit_verdict_passes_when_every_criterion_is_met_and_every_gate_passed() -> TestResult {
        let decided = judged(&tasks()?, &all_met())?;
        assert_eq!(
            (decided.verdict, decided.findings.len()),
            (Verdict::Pass, 0)
        );
        Ok(())
    }

    #[test]
    fn audit_verdict_fails_for_each_outcome_but_met() -> TestResult {
        for outcome in ["unmet", "not_attempted"] {
            let mut summary = all_met();
            summary["criteria"][1] = entry("ABC-0001", "c2", outcome);
            let decided = judged(&tasks()?, &summary)?;
            assert_eq!(decided.verdict, Verdict::Fail, "{outcome}");
            assert_eq!(
                told(&decided),
                [("R1-01", "ABC-0001", "c2", UNMET, BLOCKING)]
            );
        }
        Ok(())
    }

    #[test]
    fn audit_verdict_fails_for_a_criterion_left_out_though_another_task_has_its_id() -> TestResult {
        let mut summary = all_met();
        summary["criteria"]
            .as_array_mut()
            .ok_or("no list")?
            .remove(2);
        let decided = judged(&tasks()?, &summary)?;
        assert_eq!(decided.verdict, Verdict::Fail);
        assert_eq!(
            told(&decided),
            [("R1-01", "ABC-0002", "c1", UNMET, BLOCKING)]
        );

        let nothing = json!({"criteria": [], "findings": []});
        assert_eq!(judged(&tasks()?, &nothing)?.findings.len(), 3);
        Ok(())
    }

    #[test]
    fn audit_verdict_fails_for_a_criterion_called_met_whose_gate_failed() -> TestResult {
        let mut tasks = tasks()?;
        tasks[1].failed = vec!["gate-c1".to_owned()];
        let decided = judged(&tasks, &all_met())?;
        assert_eq!(decided.verdict, Verdict::Fail);
        assert_eq!(
            told(&decided),
            [("R1-01", "ABC-0002", "c1", UNMET, BLOCKING)]
        );
        assert!(decided.findings[0].finding.evidence.contains("gate-c1"));
        Ok(())
    }

    #[test]
    fn audit_verdict_fails_for_a_failed_gate_that_no_criterion_names() -> TestResult {
        let mut tasks = tasks()?;
        tasks[0].failed = vec!["lint".to_owned()];
        let decided = judged(&tasks, &all_met())?;
        assert_eq!(decided.verdict, Verdict::Fail);
        assert_eq!(
            told(&decided),
            [("R1-01", "ABC-0001", "-", FindingKind::Defect, BLOCKING)]
        );
        Ok(())
    }

    #[test]
    fn audit_verdict_takes_the_worst_of_two_entries_in_either_order() -> TestResult {
        for outcomes in [["met", "unmet"], ["unmet", "met"]] {
            let mut summary = all_met();
            summary["criteria"][0] = entry("ABC-0001", "c1", outcomes[0]);
            summary["criteria"]
                .as_array_mut()
                .ok_or("no list")?
                .push(entry("ABC-0001", "c1", outcomes[1]));
            let decided = judged(&tasks()?, &summary)?;
            assert_eq!(decided.verdict, Verdict::Fail, "{outcomes:?}");
            assert_eq!(
                told(&decided),
                [("R1-01", "ABC-0001", "c1", UNMET, BLOCKING)]
            );
        }
        Ok(())
    }

    #[test]
    fn audit_verdict_makes_an_unmet_criterion_called_minor_blocking() -> TestResult {
        for criterion in [Value::Null, json!("c1")] {
            let mut summary = all_met();
            let mut minor = finding("unmet_criterion", "minor");
            minor["criterion"] = criterion;
            summary["findings"] = json!([minor]);
            let decided = judged(&tasks()?, &summary)?;
            assert_eq!(decided.verdict, Verdict::Fail);
            assert_eq!(decided.findings[0].finding.severity, BLOCKING);
            assert_eq!(
                decided.findings[0].finding.disposition,
                FindingDisposition::Open
            );
        }
        Ok(())
    }

    #[test]
    fn audit_verdict_tells_an_unmet_criterion_once_with_what_the_auditor_found() -> TestResult {
        let mut summary = all_met();
        summary["criteria"][0] = entry("ABC-0001", "c1", "unmet");
        let mut same = finding("unmet_criterion", "blocking");
        same["criterion"] = json!("c1");
        summary["findings"] = json!([same]);
        let decided = judged(&tasks()?, &summary)?;
        assert_eq!(
            told(&decided),
            [("R1-01", "ABC-0001", "c1", UNMET, BLOCKING)]
        );
        let told = &decided.findings[0].finding;
        assert_eq!(told.paths, ["src/a.rs"]);
        assert!(told.evidence.contains("src/a.rs:1"), "{}", told.evidence);
        Ok(())
    }

    #[test]
    fn audit_verdict_follows_the_severity_and_numbers_the_gravest_first() -> TestResult {
        for (severity, verdict, disposition) in [
            ("blocking", Verdict::Fail, FindingDisposition::Open),
            ("major", Verdict::Fail, FindingDisposition::Open),
            ("minor", Verdict::Pass, FindingDisposition::Deferred),
        ] {
            let mut summary = all_met();
            summary["findings"] = json!([finding("defect", severity)]);
            let decided = judged(&tasks()?, &summary)?;
            assert_eq!(decided.verdict, verdict, "{severity}");
            assert_eq!(decided.findings[0].finding.disposition, disposition);
        }
        let mut summary = all_met();
        summary["findings"] = json!([finding("quality", "minor"), finding("defect", "major")]);
        let decided = judged(&tasks()?, &summary)?;
        let order: Vec<_> = told(&decided).iter().map(|one| (one.0, one.4)).collect();
        assert_eq!(
            order,
            [
                ("R1-01", FindingSeverity::Major),
                ("R1-02", FindingSeverity::Minor)
            ]
        );
        Ok(())
    }

    #[test]
    fn audit_verdict_fails_while_an_earlier_finding_is_open() -> TestResult {
        let tasks = tasks()?;
        let said = read_summary(&all_met().to_string(), &tasks)?;
        let second = NonZeroU32::MIN.saturating_add(1);
        let decided = decide(&scope()?, second, &tasks, &said, true)?;
        assert_eq!(
            (decided.verdict, decided.findings.len()),
            (Verdict::Fail, 0)
        );
        Ok(())
    }

    #[test]
    fn audit_verdict_is_unreadable_for_a_task_or_criterion_not_under_audit() -> TestResult {
        let tasks = tasks()?;
        let read = |summary: &Value| read_summary(&summary.to_string(), &tasks);
        let mut foreign = all_met();
        foreign["criteria"][0]["task"] = json!("ABC-0009");
        assert_eq!(read(&foreign), Err(Unreadable::Task("ABC-0009".parse()?)));
        let mut foreign = all_met();
        foreign["findings"] = json!([finding("defect", "minor")]);
        foreign["findings"][0]["task"] = json!("ABC-0009");
        assert_eq!(read(&foreign), Err(Unreadable::Task("ABC-0009".parse()?)));
        let mut unknown = all_met();
        unknown["criteria"][2]["criterion"] = json!("c2");
        assert_eq!(
            read(&unknown),
            Err(Unreadable::Criterion {
                task: "ABC-0002".parse()?,
                criterion: "c2".parse()?,
            })
        );
        let mut whose = all_met();
        whose["findings"] = json!([finding("defect", "minor")]);
        whose["findings"][0]["task"] = Value::Null;
        whose["findings"][0]["criterion"] = json!("c1");
        assert_eq!(read(&whose), Err(Unreadable::NoTask("c1".parse()?)));
        Ok(())
    }

    #[test]
    fn audit_verdict_is_unreadable_unless_it_is_one_object_of_the_form() -> TestResult {
        let tasks = tasks()?;
        let met = all_met().to_string();
        let mut extra = all_met();
        extra["verdict"] = json!("pass");
        for text in [
            String::new(),
            "pass".to_owned(),
            "[[], []]".to_owned(),
            format!("{met}{met}"),
            format!("Here it is: {met}"),
            format!("{met} done"),
            extra.to_string(),
            met.replacen("\"findings\"", "\"criteria\"", 1),
        ] {
            let read = read_summary(&text, &tasks);
            assert!(matches!(read, Err(Unreadable::Form(_))), "{text}: {read:?}");
        }
        assert!(read_summary(&format!("\n {met}\n"), &tasks).is_ok());
        Ok(())
    }

    #[test]
    fn audit_verdict_is_unreadable_one_byte_past_the_longest_summary() -> TestResult {
        let tasks = tasks()?;
        let met = all_met().to_string();
        let padded = |bytes: usize| format!("{met}{}", " ".repeat(bytes - met.len()));
        assert!(read_summary(&padded(SUMMARY_MAX), &tasks).is_ok());
        assert_eq!(
            read_summary(&padded(SUMMARY_MAX + 1), &tasks),
            Err(Unreadable::TooLong {
                bytes: SUMMARY_MAX + 1
            })
        );
        Ok(())
    }

    /// The index does not hold a record the log moved into a blob, so a
    /// finding that large would be lost.
    #[test]
    fn audit_verdict_keeps_a_finding_with_oversized_text_in_the_log() -> TestResult {
        let mut summary = all_met();
        let mut large = finding("defect", "major");
        large["evidence"] = json!("\u{1}".repeat(20_000));
        large["paths"] = json!(vec![format!("src/{}", "a".repeat(1_000)); 100]);
        summary["findings"] = json!([large]);
        let decided = judged(&tasks()?, &summary)?;
        assert_eq!(decided.verdict, Verdict::Fail);
        let kept = &decided.findings[0];
        assert!(kept.finding.evidence.ends_with("bytes left out]"));
        assert!(serde_json::to_vec(kept)?.len() < STATE_BODY_CAP);

        let mut summary = all_met();
        let mut wide = finding("defect", "major");
        wide["evidence"] = json!(format!("a{}", "\u{20ac}".repeat(EVIDENCE_MAX)));
        summary["findings"] = json!([wide]);
        assert!(
            judged(&tasks()?, &summary).is_ok(),
            "cut inside a character"
        );
        Ok(())
    }

    #[test]
    fn audit_verdict_folds_the_findings_past_the_last_id_into_it() -> TestResult {
        let many = |count: usize, severity: &str| -> Vec<Value> {
            (0..count)
                .map(|number| {
                    let mut one = finding("defect", severity);
                    one["evidence"] = json!(format!("src/a.rs:{number}"));
                    one
                })
                .collect()
        };
        for (count, last) in [
            (FINDINGS_MAX, "src/a.rs:98"),
            (FINDINGS_MAX + 1, "2 further"),
        ] {
            let mut summary = all_met();
            summary["findings"] = json!(many(count, "major"));
            let decided = judged(&tasks()?, &summary)?;
            assert_eq!(decided.findings.len(), FINDINGS_MAX, "{count}");
            let folded = &decided.findings[FINDINGS_MAX - 1].finding;
            assert_eq!(folded.id.as_str(), "R1-99");
            assert_eq!(folded.severity, FindingSeverity::Major);
            assert!(folded.evidence.starts_with(last), "{}", folded.evidence);
        }
        Ok(())
    }
}
