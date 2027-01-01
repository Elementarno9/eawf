//! The Batch loop: it takes the Batches of each ACTIVE Milestone to COMPLETED.
//!
//! [`decide`] is a pure function from what the index holds of one Milestone to
//! the next actions; one task per repository performs them and decides again
//! when a record changes what it decided on. So every stop is taken up by
//! deciding anew, and nothing but the log says where a Batch stands.
//!
//! The main checkout is taken by one landing or audit at a time, whatever
//! Milestone it is for. A dispatch goes on beside them.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use eawf_config::model::{ClaudeAuth, CodexAuth, DispatchDriver, Provider};
use eawf_git::land::{self, LandError};
use eawf_git::worktree::{self, WorktreeError};
use eawf_git::{CALL_LIMIT, GitError};
use eawf_jail::credential::Credential;
use eawf_layout::RuntimeKind;
use eawf_model::domain::hidden;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{BatchKey, MilestoneKey, ProjectCode, QuestionKey, RunKey, TaskKey};
use eawf_model::protocol::{BatchProgress, TaskProgress};
use eawf_model::runtime_ops::{Dispatch, TaskDispatchAnswer, TaskDispatchParams};
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, Lifecycle as _, MilestoneStatus, RunStatus, TaskStatus,
};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    self, BatchStepDone, Body, EntityRow, EntityStatusSet, ErrorSide, Kind, LandedRef, LoginAuth,
    Moved, Notice, ObjectId, RequestStamp, RunError, StatusMove, Verdict,
};
use serde_json::{Value, json};
use tokio::task::{AbortHandle, JoinError, JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::bus::Subscription;
use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded};
use crate::jail::gates::GateError;
use crate::journal;
use crate::notice::{self, Cause};
use crate::ops::Call;
use crate::ops::dispatch::{PACKET_SIZE, effective, guarded, logins, run_status, runs_of};
use crate::recovery;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::scheduler::audit::{self, AuditError};
use crate::scheduler::fix::{
    self, About, Answer, AuditFailure, Failure, LAND_CONFLICT, Limits, Next, Trip, Why,
};
use crate::scheduler::queue::{self, task_urn};
use crate::server::Hub;
use crate::worker::task_status::{self, RunMove, task_status};

/// The operation the status moves of a Batch are filed under.
const OPERATION: &str = "batch.loop";

/// The operation that starts a worker for a Task.
const DISPATCH: &str = "runtime.task.dispatch";

/// The actor of every record the loop writes.
const HUB_ACTOR: &str = "hub";

/// How long what was refused waits before it is tried again.
const RETRY: Duration = Duration::from_secs(30);

/// The longest wait before an audit is tried again that costs a Run or the
/// gates of the whole Batch each time.
const RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// How often a repository with a Batch at work is asked for, so that it is not
/// dropped as idle while the Batch waits for the operator.
const KEEP: Duration = Duration::from_secs(10 * 60);

/// The longest text of a cause one notice quotes, in bytes.
const QUOTED_MAX: usize = 2 << 10;

/// The causes of the notices this loop files and clears.
const CAUSES: [Cause; 6] = [
    Cause::DispatchWaits,
    Cause::LandingWaits,
    Cause::LandingConflict,
    Cause::AuditWaits,
    Cause::AuditHeld,
    Cause::BatchHeld,
];

/// The causes of the notices an audit files about a Batch that no login can
/// take.
const LOGIN_CAUSES: [Cause; 2] = [Cause::LoginMissing, Cause::RateLimited];

/// The settings the loop decides with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rules {
    /// Who starts the workers and the auditors.
    driver: DispatchDriver,
    /// What the fix loop stops at.
    limits: Limits,
}

/// What the index holds of one ACTIVE Milestone, as far as [`decide`] goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct View {
    /// The Milestone.
    milestone: MilestoneKey,
    /// The branch its work lands on.
    branch: Option<String>,
    rules: Rules,
    /// Whether its next Batch may start.
    trip: Trip,
    /// Its Batches, in plan order.
    batches: Vec<BatchView>,
}

/// One Batch of a [`View`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct BatchView {
    key: BatchKey,
    status: BatchStatus,
    /// Its Tasks, by priority and then in plan order, as a plan files them.
    tasks: Vec<TaskView>,
    /// Its last audit that came to a verdict.
    audit: Option<Audited>,
    /// How its last audit failed, when nothing landed since and each Task is
    /// over.
    failure: Option<AuditFailure>,
    /// Whether findings of its audits are open.
    has_findings: bool,
    /// Where the question stands about the audit nobody could read.
    unreadable: Answer,
    /// Whether the operator chose to stop it.
    is_stopping: bool,
    /// Whether it is FAILED and no plan followed.
    is_stopped: bool,
    /// Whether the last audit gave no verdict and none is to follow by itself.
    is_audit_held: bool,
    /// The notices that say what it waits for.
    told: Vec<String>,
}

/// The last audit of a Batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Audited {
    round: u32,
    passed: bool,
    /// Whether a Task landed after it.
    is_stale: bool,
}

/// One Task of a [`BatchView`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskView {
    key: TaskKey,
    status: TaskStatus,
    exclusive: bool,
    /// What the guards of a dispatch say.
    guard: Guard,
    /// Whether its last dispatch was refused.
    is_refused: bool,
    /// Where the question stands about a dispatch that no other try helps.
    refusal: Answer,
    /// How its last Run left it, when that keeps the hub from starting one.
    stopped: Option<Stopped>,
    /// Whether its last step is a commit that passed its gates, or its landing.
    is_proved: bool,
    /// Whether its landing is journalled.
    has_landed: bool,
    /// How it failed, when it is FAILED.
    failure: Option<Failure>,
    /// The notices that say what it waits for.
    told: Vec<String>,
}

/// What the guards of a dispatch say of a Task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Guard {
    /// Each holds.
    Open,
    /// Only the one that keeps an exclusive Task alone does not.
    Exclusive,
    /// Another one does not hold, for the reason given.
    Shut(String),
}

/// How the last Run of a PLANNED Task ended without doing its work.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stopped {
    /// The operator cancelled it.
    Cancelled(RunKey),
    /// It failed before its worker was at work.
    NotStarted(RunKey),
}

/// What the loop does next.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Make a PLANNED Batch ACTIVE.
    Activate(BatchKey),
    /// Land the proved work of a Task.
    Land(BatchKey, TaskKey),
    /// Start a worker for a Task.
    Dispatch(TaskKey),
    /// Audit a landed Batch in this round.
    Audit(BatchKey, NonZeroU32),
    /// Make an ACTIVE Batch COMPLETED.
    Complete(BatchKey),
    /// Make a FAILED Task PLANNED again after this Run of it.
    Retry(TaskKey, RunKey),
    /// Give a Task whose work does not apply on the branch the merge of both,
    /// then make it PLANNED again.
    Merge(TaskKey, RunKey),
    /// Make the Task that fixes the findings of this round of the audit, after
    /// so many such Tasks were given up.
    Fix(BatchKey, u32, u32),
    /// Mark the open findings as fixed by what landed since.
    Fixed(BatchKey),
    /// Put the open findings off.
    Defer(BatchKey),
    /// Ask the operator.
    Ask(About, Vec<Why>),
    /// Give up the Tasks of a Batch the operator stopped.
    Stop(BatchKey),
    /// Make a Batch with no Task left that the operator stopped FAILED.
    Fail(BatchKey),
    /// Tell the operator what only they can change.
    Tell(Told),
}

/// What only the operator can change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "each names a step that is missing"
)]
enum Told {
    /// A Task of the Batch is COMPLETED without its `landed` step.
    NotLanded(BatchKey, TaskKey),
    /// A Task of the Batch is READY_TO_INTEGRATE without a `gated` step that
    /// passed.
    NotProved(BatchKey, TaskKey),
    /// The Run of the Task failed before its worker was at work.
    NotStarted(TaskKey, RunKey),
}

/// Returns the next actions for the Milestone `view`, in the order they are
/// taken.
///
/// The first Batch that is not over becomes ACTIVE when none is. In an ACTIVE
/// one each proved Task lands and each ready Task is dispatched. Once all of
/// its Tasks are over it is audited, unless an audit is newer than the last
/// landing, and completed when that one passed. A Batch without a Task left is
/// completed unaudited, as there is nothing to audit.
///
/// What follows a FAILED Task, an audit that failed or one nobody could read
/// is what [`fix::next`] says. A Milestone that tripped makes no further Batch
/// ACTIVE, and neither does one with a Batch that was stopped.
///
/// A Task whose last Run was cancelled or did not start waits for the operator
/// to dispatch it. An exclusive Task holds back those after it, so they cannot
/// keep it waiting for ever, but for one whose dispatch was just refused. With
/// the session as the driver nothing is dispatched or audited.
fn decide(view: &View) -> Vec<Action> {
    let mut actions = Vec::new();
    for batch in &view.batches {
        if batch.status == BatchStatus::Active {
            at_work(batch, view.rules.driver, &mut actions);
        }
    }
    let Some(batch) = view.current() else {
        return actions;
    };
    match &view.trip {
        Trip::Due(number, why) if batch.status != BatchStatus::Failed => {
            let about = About::Trip(view.milestone.clone(), *number);
            actions.push(Action::Ask(about, why.clone()));
        }
        Trip::No if batch.status == BatchStatus::Planned => {
            actions.push(Action::Activate(batch.key.clone()));
        }
        Trip::No | Trip::Due(..) | Trip::Waits(_) | Trip::Replan => {}
    }
    actions
}

impl View {
    /// The Batch the Milestone is at: the ACTIVE one, else the first that is
    /// neither COMPLETED nor CANCELLED, nor FAILED with a plan applied since.
    fn current(&self) -> Option<&BatchView> {
        let mut batches = self.batches.iter();
        batches
            .clone()
            .find(|batch| batch.status == BatchStatus::Active)
            .or_else(|| {
                batches.find(|batch| match batch.status {
                    BatchStatus::Completed | BatchStatus::Cancelled => false,
                    BatchStatus::Failed => batch.is_stopped,
                    BatchStatus::Planned
                    | BatchStatus::Active
                    | BatchStatus::ReadyToMerge
                    | BatchStatus::Merging
                    | BatchStatus::MergedPendingReconciliation => true,
                })
            })
    }
}

impl BatchView {
    /// Its Tasks that were not given up.
    fn live(&self) -> impl Iterator<Item = &TaskView> {
        self.tasks
            .iter()
            .filter(|task| !matches!(task.status, TaskStatus::Dropped | TaskStatus::Cancelled))
    }

    /// The open questions about its FAILED Tasks.
    fn asked(&self) -> impl Iterator<Item = &QuestionKey> {
        self.live().filter_map(|task| match &task.failure {
            Some(Failure {
                answer: Answer::Waits(question),
                ..
            }) => Some(question),
            _ => None,
        })
    }
}

/// Adds to `actions` what [`decide`] does for the ACTIVE `batch`.
fn at_work(batch: &BatchView, driver: DispatchDriver, actions: &mut Vec<Action>) {
    let is_hub = driver == DispatchDriver::Hub;
    if batch.is_stopping {
        let key = batch.key.clone();
        let is_over = batch
            .live()
            .all(|task| task.status == TaskStatus::Completed);
        actions.push(if is_over {
            Action::Fail(key)
        } else {
            Action::Stop(key)
        });
        return;
    }
    actions.extend(missing_steps(batch));
    if batch
        .live()
        .all(|task| task.status == TaskStatus::Completed)
    {
        let key = batch.key.clone();
        actions.extend(if batch.live().next().is_none() {
            Some(Action::Complete(key))
        } else if batch.live().any(|task| !task.has_landed) {
            None
        } else {
            match batch.audit {
                Some(audit) if !audit.is_stale && audit.passed => Some(Action::Complete(key)),
                Some(audit) if !audit.is_stale => after_audit(batch),
                _ if batch.has_findings => Some(Action::Fixed(key)),
                last if is_hub
                    && !batch.is_audit_held
                    && fix::next(&batch.unreadable, &[]) == Next::Again =>
                {
                    let round = last.map_or(0, |audit| audit.round);
                    Some(Action::Audit(key, NonZeroU32::MIN.saturating_add(round)))
                }
                _ => None,
            }
        });
        return;
    }
    for task in batch.live() {
        let is_waiting = task.status == TaskStatus::ReadyToIntegrate;
        if is_waiting && task.is_proved {
            actions.push(Action::Land(batch.key.clone(), task.key.clone()));
        }
        actions.extend(after_failure(batch, task).filter(|next| !is_of_effort(next)));
    }
    // One question at a time asks for more effort: another Task that waits
    // for nothing else is asked about once that one is answered.
    let is_asked = batch.asked().next().is_some()
        || actions.iter().any(|next| matches!(next, Action::Ask(..)));
    if !is_asked {
        let mut all = batch.live().filter_map(|task| after_failure(batch, task));
        actions.extend(all.find(is_of_effort));
    }
    // One the operator is asked about keeps no other Task waiting.
    let planned = || {
        batch
            .live()
            .filter(|task| task.status == TaskStatus::Planned)
            .filter(|task| fix::next(&task.refusal, &[]) == Next::Again)
    };
    for task in planned() {
        if let Some(Stopped::NotStarted(run)) = &task.stopped {
            let told = Told::NotStarted(task.key.clone(), run.clone());
            actions.push(Action::Tell(told));
        }
    }
    if !is_hub {
        return;
    }
    let mut is_first = true;
    for task in planned().filter(|task| task.stopped.is_none()) {
        match &task.guard {
            Guard::Shut(_) => {}
            // It may be refused again, so nothing waits for it.
            Guard::Exclusive if task.is_refused => {}
            Guard::Open if task.is_refused => {
                actions.push(Action::Dispatch(task.key.clone()));
            }
            Guard::Exclusive => break,
            Guard::Open if task.exclusive && !is_first => break,
            Guard::Open => {
                actions.push(Action::Dispatch(task.key.clone()));
                is_first = false;
                if task.exclusive {
                    break;
                }
            }
        }
    }
}

/// Whether `action` asks about a Task for the effort alone.
fn is_of_effort(action: &Action) -> bool {
    matches!(action, Action::Ask(About::Task(..), why) if matches!(**why, [Why::Effort(_)]))
}

/// What follows the failure of `task` of `batch`; `None` for a Task that is not
/// FAILED or waits for the operator.
fn after_failure(batch: &BatchView, task: &TaskView) -> Option<Action> {
    let failure = task.failure.as_ref()?;
    let (key, run) = (task.key.clone(), failure.run.clone());
    match fix::next(&failure.answer, &failure.why) {
        Next::Again if failure.is_conflict => Some(Action::Merge(key, run)),
        Next::Again => Some(Action::Retry(key, run)),
        Next::Ask(why) => Some(Action::Ask(About::Task(batch.key.clone(), key, run), why)),
        Next::Wait | Next::Defer => None,
    }
}

/// What follows the last audit of `batch`, which failed and after which
/// nothing landed; `None` while the operator is asked. With each finding put
/// off the Batch is over.
fn after_audit(batch: &BatchView) -> Option<Action> {
    let key = batch.key.clone();
    let failure = batch.failure.as_ref()?;
    if !batch.has_findings {
        return Some(Action::Complete(key));
    }
    let (round, given_up) = (failure.round, failure.given_up);
    match fix::next(&failure.answer, &failure.why) {
        Next::Again => Some(Action::Fix(key, round, given_up)),
        Next::Ask(why) => Some(Action::Ask(About::Audit(key, round, given_up), why)),
        Next::Defer => Some(Action::Defer(key)),
        Next::Wait => None,
    }
}

/// Says which Tasks of `batch` have a status that a step of theirs should have
/// led to and did not. How they came by it is not guessed, so the operator
/// decides.
fn missing_steps(batch: &BatchView) -> impl Iterator<Item = Action> {
    batch.live().filter_map(|task| {
        let (batch, key) = (batch.key.clone(), task.key.clone());
        if task.status == TaskStatus::Completed && !task.has_landed {
            Some(Action::Tell(Told::NotLanded(batch, key)))
        } else if task.status == TaskStatus::ReadyToIntegrate && !task.is_proved {
            Some(Action::Tell(Told::NotProved(batch, key)))
        } else {
            None
        }
    })
}

/// Reads the [`View`] of each ACTIVE Milestone of the repository `project`
/// from `index`, in key order, with its settings `rules`.
fn views(index: &Index, runs: RunsLoaded, project: &ProjectCode, rules: Rules) -> Vec<View> {
    index
        .created_rows()
        .filter_map(|row| match row {
            EntityRow::Milestone(row) => Some(row),
            EntityRow::Track(_) | EntityRow::Batch(_) | EntityRow::Task(_) | EntityRow::Run(_) => {
                None
            }
        })
        .filter(|row| {
            index.moved_status(EntityKind::Milestone, row.key.as_str())
                == Some(MilestoneStatus::Active.as_str())
        })
        .map(|row| {
            let effort = fix::efforts(index, runs, &row.key);
            let is_over = effort.is_over(rules.limits.effort_percent);
            View {
                milestone: row.key.clone(),
                branch: row.branch.clone(),
                rules,
                trip: fix::trip(index, runs, &row.key, &effort),
                batches: index
                    .milestone_batches(row.key.as_str())
                    .iter()
                    .filter_map(|batch| {
                        batch_view(index, runs, project, batch, (rules.limits, is_over))
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Reads the [`BatchView`] of `batch`; `None` when it has no status. `limits`
/// are those of the fix loop, with whether its effort is over.
fn batch_view(
    index: &Index,
    runs: RunsLoaded,
    project: &ProjectCode,
    batch: &BatchKey,
    limits: (Limits, bool),
) -> Option<BatchView> {
    let status = batch_status(index, runs, batch)?;
    let subject = batch_urn(project, batch);
    let tasks = index
        .batch_tasks(batch.as_str())
        .iter()
        .filter_map(|task| {
            let is_at_work = status == BatchStatus::Active;
            task_view(index, runs, project, (batch, is_at_work), task, limits)
        })
        .collect();
    let last = index.last_audit(batch.as_str(), runs);
    let is_stale = index.has_landed_since_audit(batch.as_str(), runs);
    let round = last.map_or(0, |audit| audit.round);
    let failed = last.filter(|audit| !is_stale && !is_pass(audit.verdict));
    let stopped_at = fix::stopped(index, runs, batch, last);
    // A plan may come before the Batch is FAILED, as its Runs end first.
    let is_replanned = index
        .batch_milestone(batch.as_str())
        .zip(stopped_at)
        .is_some_and(|(milestone, at)| fix::is_planned_since(index, milestone, at));
    Some(BatchView {
        key: batch.clone(),
        status,
        tasks,
        audit: last.map(|audit| Audited {
            round: audit.round,
            passed: is_pass(audit.verdict),
            is_stale,
        }),
        failure: failed.zip(subject.as_ref()).map(|(audit, scope)| {
            fix::audit_failure(index, runs, (batch, scope), audit, limits.0, limits.1)
        }),
        has_findings: subject
            .as_ref()
            .is_some_and(|scope| fix::open_findings(index, scope, round).next().is_some()),
        unreadable: fix::unreadable(index, runs, batch, round.saturating_add(1)).0,
        is_stopping: stopped_at.is_some(),
        is_stopped: index.is_stopped(batch.as_str()) && !is_replanned,
        is_audit_held: notice_of(index, runs, Cause::AuditHeld, subject.as_ref()).is_some(),
        told: told(index, runs, subject.as_ref()),
    })
}

/// Whether an audit with `verdict` lets its Batch be completed.
const fn is_pass(verdict: Verdict) -> bool {
    matches!(verdict, Verdict::Pass | Verdict::PassWithFollowups)
}

/// Reads the [`TaskView`] of `task` of `batch`, whose guards are only asked
/// when the Batch is at work; `None` when it has no status. `limits` are as
/// for [`batch_view`].
fn task_view(
    index: &Index,
    runs: RunsLoaded,
    project: &ProjectCode,
    (batch, is_at_work): (&BatchKey, bool),
    task: &TaskKey,
    (limits, is_over): (Limits, bool),
) -> Option<TaskView> {
    let EntityRow::Task(row) = index.row(EntityKind::Task, task.as_str())? else {
        return None;
    };
    let status = task_status(index, task, runs)?;
    let is_planned = status == TaskStatus::Planned;
    let refused = (is_planned && is_at_work)
        .then(|| guarded(index, runs, project, task).err())
        .flatten();
    let guard = match refused {
        None => Guard::Open,
        Some(refused) if refused.guard.as_deref() == Some("exclusive") => Guard::Exclusive,
        Some(refused) => Guard::Shut(shown(&refused.message)),
    };
    let last = index
        .last_steps(batch.as_str(), runs)
        .and_then(|steps| steps.get(task.as_str()))
        .map(|step| &step.step);
    let has_landed = matches!(last, Some(BatchStepDone::Landed(_)));
    let is_gated = matches!(
        last,
        Some(BatchStepDone::Gated(gated)) if gated.passed && gated.commit.is_some()
    );
    let subject = task_urn(project, task).ok();
    Some(TaskView {
        key: task.clone(),
        status,
        exclusive: row.exclusive,
        guard,
        is_refused: false,
        refusal: if is_planned {
            fix::refused(index, runs, batch, task).0
        } else {
            Answer::None
        },
        stopped: is_planned.then(|| stopped(index, runs, task)).flatten(),
        is_proved: is_gated || has_landed,
        has_landed,
        failure: (status == TaskStatus::Failed)
            .then(|| fix::failure(index, runs, (batch, task), limits, is_over))
            .flatten(),
        told: told(index, runs, subject.as_ref()),
    })
}

/// How the last Run that worked for the PLANNED `task` in its Batch stopped;
/// `None` when it has none or may have another one.
fn stopped(index: &Index, runs: RunsLoaded, task: &TaskKey) -> Option<Stopped> {
    let (run, status) = runs_of(index, runs, task)
        .into_iter()
        .rfind(|(run, _)| index.run_batch(run.as_str()).is_some())?;
    if status == RunStatus::Cancelled {
        return Some(Stopped::Cancelled(run));
    }
    index
        .is_put_back(task.as_str())
        .then_some(Stopped::NotStarted(run))
}

/// The status of `batch`; `None` for one of a status the model lacks.
fn batch_status(index: &Index, runs: RunsLoaded, batch: &BatchKey) -> Option<BatchStatus> {
    match index.status(&EntityRef::Batch(batch.clone()), runs)? {
        CurrentStatus::Known(EntityStatus::Batch(status)) => Some(status),
        CurrentStatus::Known(_) | CurrentStatus::Legacy(_) => None,
    }
}

/// The URN of `batch` in the repository `project`; `None` when it does not
/// form, which no key causes.
pub(super) fn batch_urn(project: &ProjectCode, batch: &BatchKey) -> Option<Urn> {
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Batch(batch.clone()),
    })
    .ok()
}

/// The notice of `cause` about `subject` that stands.
fn notice_of<'i>(
    index: &'i Index,
    runs: RunsLoaded,
    cause: Cause,
    subject: Option<&Urn>,
) -> Option<&'i Notice> {
    index.notices(runs).get(&notice::key(cause, Some(subject?)))
}

/// The texts of the notices about `subject` that this loop files, and that an
/// audit files about a login.
fn told(index: &Index, runs: RunsLoaded, subject: Option<&Urn>) -> Vec<String> {
    CAUSES
        .iter()
        .chain(&LOGIN_CAUSES)
        .filter_map(|cause| notice_of(index, runs, *cause, subject))
        .map(|notice| notice.text.clone())
        .collect()
}

/// Where the Batch of the first ACTIVE Milestone of `project` stands and what
/// it waits for; `None` when no Milestone is ACTIVE or each of its Batches is
/// over. `driver` is the repository's `dispatch.driver`.
pub(crate) fn progress(
    index: &Index,
    runs: RunsLoaded,
    project: &ProjectCode,
    driver: DispatchDriver,
) -> Option<BatchProgress> {
    // No limit changes what a Batch waits for once the question is open.
    let rules = Rules {
        driver,
        limits: Limits::default(),
    };
    let view = views(index, runs, project, rules).into_iter().next()?;
    let batch = view.current()?;
    Some(BatchProgress {
        key: batch.key.clone(),
        status: batch.status,
        tasks: batch
            .tasks
            .iter()
            .map(|task| TaskProgress {
                key: task.key.clone(),
                status: task.status,
            })
            .collect(),
        waits_for: waits(&view.trip, batch, driver),
    })
}

/// The line for the question `question`, which `what` waits for.
fn waits_for_answer(what: &str, question: &QuestionKey) -> String {
    format!("{what} waits for your answer to {question}; eawf question list shows it")
}

/// What `batch` of a Milestone with the trip `trip` waits for, one line each.
fn waits(trip: &Trip, batch: &BatchView, driver: DispatchDriver) -> Vec<String> {
    let key = &batch.key;
    let of_trip = match trip {
        Trip::Waits(question) => Some(waits_for_answer("the next Batch", question)),
        Trip::Replan => Some(
            "no further Batch starts until you apply a new plan of the Milestone, as you chose"
                .to_owned(),
        ),
        Trip::No | Trip::Due(..) => None,
    };
    if batch.status == BatchStatus::Failed {
        return vec![format!(
            "{key} was stopped; no later Batch starts until you apply a new plan of the Milestone"
        )];
    }
    if batch.status != BatchStatus::Active {
        let is = format!("{key} is {}", batch.status.as_str());
        return of_trip.into_iter().chain([is]).collect();
    }
    if batch.is_stopping {
        return vec![format!("{key} stops, as you chose")];
    }
    let mut lines = batch.told.clone();
    lines.extend(of_trip);
    let of_audit = batch.failure.as_ref().map(|failure| &failure.answer);
    for answer in of_audit.into_iter().chain([&batch.unreadable]) {
        if let Answer::Waits(question) = answer {
            lines.push(waits_for_answer(key.as_str(), question));
        }
    }
    for task in batch.live() {
        let key = &task.key;
        if !task.told.is_empty() {
            lines.extend(task.told.iter().cloned());
            continue;
        }
        lines.extend(match task.status {
            TaskStatus::Planned if let Answer::Waits(question) = &task.refusal => Some(
                waits_for_answer(&format!("{key} cannot start and"), question),
            ),
            TaskStatus::Planned => Some(match (&task.stopped, &task.guard) {
                (Some(Stopped::Cancelled(run)), _) => {
                    format!("{run} of {key} was cancelled; eawf run dispatch {key} starts another")
                }
                (Some(Stopped::NotStarted(run)), _) => format!("{run} of {key} did not start"),
                (None, Guard::Shut(why)) => why.clone(),
                (None, Guard::Exclusive) => {
                    format!("{key} starts once no other Task keeps it from running")
                }
                (None, Guard::Open) if driver == DispatchDriver::Session => {
                    format!("{key} waits for your session to dispatch it")
                }
                (None, Guard::Open) => format!("{key} starts next"),
            }),
            TaskStatus::Claimed => Some(format!("the Run of {key} waits to start")),
            TaskStatus::Running => Some(format!("the Run of {key} is at work")),
            TaskStatus::ReadyToIntegrate if task.is_proved => Some(format!("{key} is to land")),
            TaskStatus::ReadyToIntegrate => Some(format!(
                "{key} has no commit that the hub proved with its gates, so it does not land"
            )),
            TaskStatus::Failed => Some(match &task.failure {
                Some(Failure {
                    answer: Answer::Waits(question),
                    ..
                }) => waits_for_answer(&format!("{key} is FAILED and"), question),
                // Any other one would be tried again by now.
                Some(Failure {
                    answer: Answer::None,
                    ..
                }) if let Some(question) = batch.asked().next() => {
                    waits_for_answer(&format!("{key} is FAILED and first"), question)
                }
                _ => format!("{key} failed and is tried again"),
            }),
            TaskStatus::Draft | TaskStatus::Deferred => {
                Some(format!("{key} is {}", task.status.as_str()))
            }
            TaskStatus::Completed | TaskStatus::Dropped | TaskStatus::Cancelled => None,
        });
    }
    if lines.is_empty() {
        lines.push(format!("the audit of {}", batch.key));
    }
    lines
}

/// The loops of one hub, one per repository.
#[derive(Debug, Default)]
pub(crate) struct Loops {
    /// The hub, once it has recovered: no loop acts before.
    hub: OnceLock<Weak<Hub>>,
    /// The repositories whose loop runs, each with whether it was asked for
    /// since it last looked.
    running: Mutex<BTreeMap<ProjectCode, bool>>,
}

impl Loops {
    /// Has the loop of the repository `state` run, if the hub has recovered.
    /// It looks at the log from then on, so a caller about to write asks first.
    pub(crate) fn follow(&self, state: &Arc<RepoState>) {
        let Some(hub) = self.hub.get().and_then(Weak::upgrade) else {
            return;
        };
        let runs = self.lock().insert(state.project().clone(), true).is_some();
        if !runs {
            watched(hub, Arc::clone(state));
        }
    }

    /// Whether the loop of `project` ends, which it does unless it was asked
    /// for since it last looked.
    fn ends(&self, project: &ProjectCode) -> bool {
        let mut running = self.lock();
        let is_asked = running.insert(project.clone(), false) == Some(true);
        if !is_asked {
            running.remove(project);
        }
        !is_asked
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<ProjectCode, bool>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Starts the loop of the repository `state` of `hub` under [`watch`].
fn watched(hub: Arc<Hub>, state: Arc<RepoState>) -> AbortHandle {
    let (held, project) = (Arc::downgrade(&hub), state.project().clone());
    let task = tokio::spawn(drive(hub, state));
    let handle = task.abort_handle();
    tokio::spawn(watch(held, project, task));
    handle
}

/// Forgets the loop `task` of the repository `project` of `hub` if it fails on
/// a defect, so that the next plan or Run starts it again.
async fn watch(hub: Weak<Hub>, project: ProjectCode, task: JoinHandle<()>) {
    if let Err(error) = task.await
        && let Some(hub) = hub.upgrade()
    {
        tracing::error!(project = project.as_str(), %error, "its Batches do not go on");
        hub.workers.loops.lock().remove(&project);
    }
}

/// Starts the loop of each repository `hub` has open, which are those with a
/// plan or a Run once recovery is done, and lets every later plan and Run
/// start the one of its repository.
pub async fn at_boot(hub: &Arc<Hub>) {
    // A second start changes nothing: the hub is the same.
    let _ = hub.workers.loops.hub.set(Arc::downgrade(hub));
    let open: Vec<ProjectCode> = hub
        .repos
        .loaded()
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    let entries = match hub.registry.list() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(?error, "no Batch goes on: the registry cannot be read");
            return;
        }
    };
    for entry in entries {
        if !open.contains(&entry.code) {
            continue;
        }
        match repo_for(hub, &entry.main_root).await {
            Ok(state) => hub.workers.loops.follow(&state),
            Err(error) => {
                tracing::warn!(
                    project = entry.code.as_str(),
                    ?error,
                    "its Batches do not go on"
                );
            }
        }
    }
}

/// What a job of the loop came to.
#[derive(Debug)]
enum Done {
    /// Each Task was dispatched but those named.
    Dispatched(Vec<TaskKey>),
    /// The landings, the merges or a stop are over; whether one waits.
    Landed(bool),
    /// The audit of the Batch is over.
    Audited(BatchKey, Again),
}

/// Whether an audit is tried again by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Again {
    /// It is not: it has a verdict, or the next one would end the same way.
    No,
    /// It is, as often as it takes: the try ended before it cost a Run.
    Later,
    /// It is, after a wait that grows to [`RETRY_MAX`], as each try costs the
    /// gates of the whole Batch and a Run.
    Slower,
    /// It is once a login can take it.
    Login(LoginWait),
}

/// The logins that could take an auditor at one time, each with when its
/// credential was written, which a sign-in changes; `None` for an API key.
type SignIns = Vec<(Provider, LoginAuth, Option<SystemTime>)>;

/// An audit that waits for a login.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoginWait {
    /// Those there were when it began.
    before: SignIns,
    /// Those of them that a provider has refused since.
    refused: SignIns,
    /// When it is tried again with no new login, as a rate limit may be over.
    at: Instant,
    /// The cause and the text of the notice that says so.
    told: (Cause, String),
}

impl LoginWait {
    /// Whether it is tried again at `now`, when there are the logins `free`.
    fn is_over(&self, free: &SignIns, now: Instant) -> bool {
        free.iter()
            .filter(|one| !self.refused.contains(one))
            .any(|one| !self.before.contains(one) || self.at <= now)
    }
}

/// A Task to dispatch, beside the branch of its Milestone.
type Start = (String, TaskKey);

/// A Task of a Batch to land, beside the branch of its Milestone.
type Landing = (String, BatchKey, TaskKey);

/// A Task whose work does not apply on the branch of its Milestone, which goes
/// before it, and the Run that did the work.
type Merge = (String, TaskKey, RunKey);

/// A Batch to audit in the round given, beside the branch of its Milestone.
type Audit = (String, BatchKey, NonZeroU32);

/// What was decided and takes longer than a record.
#[derive(Debug, Default)]
struct Wanted {
    dispatches: Vec<Start>,
    stops: Vec<BatchKey>,
    merges: Vec<Merge>,
    landings: Vec<Landing>,
    audits: Vec<Audit>,
}

/// A job for the main checkout.
#[derive(Debug, PartialEq, Eq)]
enum ForCheckout {
    /// Stop these Batches, merge, then land. A stop takes no checkout, but a
    /// landing beside it would land a Task that is being given up.
    Land(Vec<BatchKey>, Vec<Merge>, Vec<Landing>),
    Audit(Audit),
}

/// The job that has the main checkout.
#[derive(Debug)]
struct Checkout {
    job: tokio::task::Id,
    /// The Batch it audits; `None` for a landing.
    audits: Option<BatchKey>,
    /// When the landings that wait for it are worth a notice.
    told_at: Instant,
}

/// What a loop has under way and what it tries again later.
#[derive(Debug, Default)]
struct Under {
    /// The job that dispatches.
    dispatching: Option<tokio::task::Id>,
    /// The job that has the main checkout: a landing or an audit.
    checkout: Option<Checkout>,
    /// When each refused Task may be dispatched again; it stays here until it
    /// is no longer PLANNED.
    dispatch_at: BTreeMap<TaskKey, Instant>,
    /// When the landings are tried again, if no record wakes the loop before.
    land_at: Option<Instant>,
    /// When each audit without a verdict is tried again.
    audit_at: BTreeMap<BatchKey, Instant>,
    /// How many audits of each Batch ended in a row without a result of the
    /// gates.
    gate_tries: BTreeMap<BatchKey, u32>,
    /// The audits that wait for a login.
    login_waits: BTreeMap<BatchKey, LoginWait>,
    /// When the logins are looked at again for them.
    login_at: Option<Instant>,
    /// Whether a record came since the landings under way began: what was in
    /// the way of one may be gone.
    is_woken: bool,
    /// When the loop goes on after a record was not written or a job failed.
    step_at: Option<Instant>,
}

impl Under {
    /// Takes in how a job ended.
    fn ended(&mut self, done: Result<(tokio::task::Id, Done), JoinError>) {
        let again = Instant::now() + RETRY;
        let id = match done {
            Ok((id, done)) => {
                match done {
                    Done::Dispatched(refused) => {
                        self.dispatch_at
                            .extend(refused.into_iter().map(|task| (task, again)));
                    }
                    Done::Landed(waits) => {
                        self.land_at = (waits && !self.is_woken).then_some(again);
                    }
                    Done::Audited(batch, Again::No) => {
                        self.gate_tries.remove(&batch);
                    }
                    Done::Audited(batch, Again::Later) => {
                        self.audit_at.insert(batch, again);
                    }
                    Done::Audited(batch, Again::Slower) => {
                        let tries = self.gate_tries.entry(batch.clone()).or_default();
                        let wait = RETRY.saturating_mul(2_u32.saturating_pow(*tries));
                        *tries += 1;
                        self.audit_at
                            .insert(batch, Instant::now() + wait.min(RETRY_MAX));
                    }
                    Done::Audited(batch, Again::Login(wait)) => {
                        self.gate_tries.remove(&batch);
                        self.login_waits.insert(batch, wait);
                    }
                }
                id
            }
            Err(error) => {
                tracing::error!(%error, "a step of a Batch failed");
                self.step_at = Some(again);
                error.id()
            }
        };
        self.dispatching = self.dispatching.take().filter(|job| *job != id);
        self.checkout = self.checkout.take().filter(|checkout| checkout.job != id);
    }

    /// Takes in that a record was written. A landing is tried again on each: it
    /// is cheap, and what was in its way may be gone.
    fn woken(&mut self) {
        self.land_at = None;
        self.is_woken = true;
    }

    /// Forgets each wait for a login that is over now that there are the logins
    /// `free`, a Run has completed on the logins `proved` since they were
    /// refused, or the Batch is not among `active`, which are at work.
    fn signed_in(
        &mut self,
        free: &SignIns,
        proved: &[(Provider, LoginAuth)],
        active: &BTreeSet<&BatchKey>,
    ) {
        let now = Instant::now();
        self.login_waits.retain(|batch, wait| {
            let mut refused = wait.refused.iter();
            active.contains(batch)
                && !wait.is_over(free, now)
                && !refused.any(|(provider, auth, _)| proved.contains(&(*provider, *auth)))
        });
        self.login_at = (!self.login_waits.is_empty()).then(|| now + RETRY);
    }

    /// What of `wanted` starts now: the Tasks to dispatch, and the job for the
    /// main checkout. Landings go before an audit.
    fn starts(&self, wanted: Wanted) -> (Vec<Start>, Option<ForCheckout>) {
        if self.step_at.is_some() {
            // The store refuses, or a job failed on a defect: nothing is
            // hurried.
            return (Vec::new(), None);
        }
        let mut dispatches = wanted.dispatches;
        let now = Instant::now();
        dispatches.retain(|(_, task)| {
            self.dispatching.is_none() && self.dispatch_at.get(task).is_none_or(|at| *at <= now)
        });
        let checkout = if self.checkout.is_some() {
            None
        } else if self.land_at.is_none()
            && !(wanted.stops.is_empty() && wanted.merges.is_empty() && wanted.landings.is_empty())
        {
            Some(ForCheckout::Land(
                wanted.stops,
                wanted.merges,
                wanted.landings,
            ))
        } else {
            let mut audits = wanted.audits.into_iter();
            audits
                .find(|(_, batch, _)| {
                    !self.audit_at.contains_key(batch) && !self.login_waits.contains_key(batch)
                })
                .map(ForCheckout::Audit)
        };
        (dispatches, checkout)
    }

    /// Forgets each time that has come.
    fn elapse(&mut self) {
        let now = Instant::now();
        self.audit_at.retain(|_, at| *at > now);
        self.land_at = self.land_at.filter(|at| *at > now);
        self.login_at = self.login_at.filter(|at| *at > now);
        self.step_at = self.step_at.filter(|at| *at > now);
    }

    /// The next time something is tried again.
    fn next(&self) -> Option<Instant> {
        let now = Instant::now();
        let told = self.checkout.as_ref().map(|checkout| checkout.told_at);
        let dispatches = self.dispatch_at.values().filter(|at| **at > now);
        dispatches
            .chain(self.audit_at.values())
            .copied()
            .chain(self.land_at)
            .chain(self.login_at)
            .chain(self.step_at)
            .chain(told.filter(|at| *at > now))
            .min()
    }
}

/// What ended a wait of the loop.
enum Woken {
    /// A record was written that it decides on.
    Fact,
    /// The repository's writer ended, or the loop fell behind its records.
    Cut,
    /// A job ended.
    Job(Result<(tokio::task::Id, Done), JoinError>),
    /// It is time to look again.
    Time,
    /// The hub stops.
    Drain,
}

/// Runs the loop of the repository `state` of `hub` until the hub drains, or
/// the repository is closed with no Batch at work. It holds the repository
/// only while it acts, as closing one waits for its last holder.
async fn drive(hub: Arc<Hub>, state: Arc<RepoState>) {
    let project = state.project().clone();
    let main = state.repo().main_root.clone();
    let mut draining = Box::pin(state.draining());
    let mut known = Arc::downgrade(&state);
    let mut held = Some(state);
    let mut facts: Option<Subscription> = None;
    let mut under = Under::default();
    let mut jobs: JoinSet<Done> = JoinSet::new();
    loop {
        let state = match held.take().or_else(|| known.upgrade()) {
            Some(state) => state,
            None => match repo_for(&hub, &main).await {
                Ok(state) => {
                    known = Arc::downgrade(&state);
                    facts = None;
                    state
                }
                Err(refusal) => {
                    tracing::warn!(
                        project = project.as_str(),
                        ?refusal,
                        "its Batches do not go on for now"
                    );
                    if is_gone(&refusal) {
                        hub.workers.loops.lock().remove(&project);
                        break;
                    }
                    tokio::select! {
                        () = &mut draining => break,
                        () = tokio::time::sleep(RETRY) => continue,
                    }
                }
            },
        };
        let is_new = facts.is_none();
        if is_new {
            // Before the log is read, so nothing falls between the two.
            facts = state.bus().subscribe(None).ok().map(|(_, facts)| facts);
        }
        hub.workers.loops.lock().insert(project.clone(), false);
        let is_at_work = pass(&hub, &state, is_new, &mut under, &mut jobs).await;
        drop(state);
        let again = under.next();
        let keep = is_at_work.then(|| Instant::now() + KEEP);
        let woken = tokio::select! {
            () = &mut draining => Woken::Drain,
            Some(done) = jobs.join_next_with_id() => Woken::Job(done),
            is_open = next_fact(&mut facts) => if is_open { Woken::Fact } else { Woken::Cut },
            () = until(again.into_iter().chain(keep).min()) => Woken::Time,
        };
        match woken {
            Woken::Drain => break,
            Woken::Job(done) => under.ended(done),
            Woken::Fact => under.woken(),
            Woken::Cut if is_at_work || !hub.workers.loops.ends(&project) => {
                known = Weak::new();
                facts = None;
            }
            Woken::Cut => break,
            // To ask for the repository keeps it open.
            Woken::Time => held = repo_for(&hub, &main).await.ok(),
        }
        under.elapse();
    }
    // A landing under way ends by itself, and an audit with its Run.
    jobs.detach_all();
}

/// Whether `refusal` says that the repository is no longer this hub's: another
/// one runs its Batches, or nobody does.
fn is_gone(refusal: &Refusal) -> bool {
    match refusal {
        Refusal::Domain(error) => matches!(
            error.code,
            ErrorCode::RepoNotRegistered | ErrorCode::RepoOwnedByInstance
        ),
        Refusal::Internal(_) => false,
    }
}

/// Waits until `at`, for ever without a time.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Waits for the next record of `facts` that the loop decides on. Returns
/// false once there are no more.
async fn next_fact(facts: &mut Option<Subscription>) -> bool {
    let Some(facts) = facts else {
        return false;
    };
    while let Some(event) = facts.next().await {
        // Notices are left out: this loop writes them about what it could not
        // do, and would try that again at once.
        if matches!(
            event.record.payload.kind(),
            Kind::PlanApplied
                | Kind::QuestionSet
                | Kind::EntityCreated
                | Kind::EntityStatus
                | Kind::TaskStatus
                | Kind::RunStatus
                | Kind::BatchStep
                | Kind::FindingRecorded
        ) {
            return true;
        }
    }
    false
}

/// Returns the `dispatch.driver` of the repository `state` in the settings of
/// `hub`; the hub when it cannot be read, as a dispatch then says why.
pub(crate) async fn driver(hub: &Hub, state: &RepoState) -> DispatchDriver {
    let (file, repo) = (hub.workers.user_config.clone(), state.repo().clone());
    let read = tokio::task::spawn_blocking(move || {
        let effective = effective(&file, &repo).ok()?;
        let value = effective.settings.get("dispatch.driver")?.value.clone()?;
        value.try_into().ok()
    });
    read.await.ok().flatten().unwrap_or(DispatchDriver::Hub)
}

/// The provider of the settings that the log calls `recorded`.
const fn provider(recorded: record::Provider) -> Provider {
    match recorded {
        record::Provider::Claude => Provider::Claude,
        record::Provider::Codex => Provider::Codex,
    }
}

/// Returns the logins that could take an auditor of the repository `state` now:
/// each that the settings name, is there and is neither rate limited nor known
/// to have expired.
async fn sign_ins(hub: &Arc<Hub>, state: &RepoState) -> SignIns {
    let (hub, repo) = (Arc::clone(hub), state.repo().clone());
    let read = tokio::task::spawn_blocking(move || {
        let workers = &hub.workers;
        let logins = logins(&effective(&workers.user_config, &repo).ok()?).ok()?;
        let claude = match logins.claude {
            Some(ClaudeAuth::Subscription) => Some(LoginAuth::Subscription),
            Some(ClaudeAuth::ApiKey) => Some(LoginAuth::ApiKey),
            Some(ClaudeAuth::None) | None => None,
        };
        let codex = logins.codex.map(|auth| match auth {
            CodexAuth::Subscription => LoginAuth::Subscription,
            CodexAuth::ApiKey => LoginAuth::ApiKey,
        });
        let free = [(Provider::Claude, claude), (Provider::Codex, codex)]
            .into_iter()
            .filter_map(|(provider, auth)| Some((provider, auth?)))
            .filter(|(provider, auth)| !hub.scheduler.logins.paused(*provider, *auth))
            .filter_map(|(provider, auth)| {
                let file = match workers.credential(provider, auth).ok()? {
                    Credential::Claude { .. } => Some(workers.claude_token.clone()),
                    Credential::Codex { file } => Some(file),
                    Credential::ApiKey(_) | Credential::None => None,
                };
                let written = file.and_then(|file| std::fs::metadata(file).ok()?.modified().ok());
                Some((provider, auth, written))
            });
        Some(free.collect())
    });
    // A setting that cannot be read names none, and is read again soon.
    read.await.ok().flatten().unwrap_or_default()
}

/// Returns the settings the loop of the repository `state` decides with, as
/// `hub` has them; the default of each that cannot be read.
async fn rules(hub: &Hub, state: &RepoState) -> Rules {
    let (file, repo) = (hub.workers.user_config.clone(), state.repo().clone());
    let read = tokio::task::spawn_blocking(move || {
        let effective = effective(&file, &repo).ok()?;
        let number = |leaf: &str| -> Option<u32> {
            let value = effective.settings.get(leaf)?.value.clone()?;
            value.try_into().ok()
        };
        let default = Limits::default();
        Some(Limits {
            max_rounds: number("approvals.fix_loop.max_rounds").unwrap_or(default.max_rounds),
            effort_percent: number("approvals.fix_loop.effort_percent")
                .unwrap_or(default.effort_percent),
        })
    });
    Rules {
        driver: driver(hub, state).await,
        limits: read.await.ok().flatten().unwrap_or_default(),
    }
}

/// Decides once for each ACTIVE Milestone of `state` and takes the actions:
/// the short ones here, each other one in a job of `jobs` unless `under` says
/// that it waits or that its place is taken. `is_new` says that the repository
/// was just opened: what the hub gave up on is tried once more then.
///
/// Returns whether a Batch is at work, or may be as the log cannot be read.
async fn pass(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    is_new: bool,
    under: &mut Under,
    jobs: &mut JoinSet<Done>,
) -> bool {
    let runs = match state.load_runs().await {
        Ok(runs) => runs,
        Err(error) => {
            tracing::error!(project = state.project().as_str(), %error, "its Batches do not go on for now");
            under.step_at = Some(Instant::now() + RETRY);
            return true;
        }
    };
    let rules = rules(hub, state).await;
    let refused: BTreeSet<TaskKey> = under.dispatch_at.keys().cloned().collect();
    let read = || {
        let mut all = state.read(|index| views(index, runs, state.project(), rules));
        let batches = all.iter_mut().flat_map(|view| &mut view.batches);
        for task in batches.flat_map(|batch| &mut batch.tasks) {
            task.is_refused = refused.contains(&task.key);
        }
        all
    };
    let mut all = read();
    settle(state, runs, &all, is_new).await;
    if is_new {
        all = read();
    }
    let batches = all.iter().flat_map(|view| &view.batches);
    let planned: BTreeSet<&TaskKey> = batches
        .flat_map(|batch| &batch.tasks)
        .filter(|task| task.status == TaskStatus::Planned)
        .map(|task| &task.key)
        .collect();
    under.dispatch_at.retain(|task, _| planned.contains(task));
    let mut wanted = Wanted::default();
    for view in &all {
        for action in decide(view) {
            // The plan that made the Milestone gave it one.
            let branch = view.branch.clone().unwrap_or_default();
            let moved = match &action {
                Action::Activate(batch) | Action::Complete(batch) | Action::Fail(batch) => {
                    // The hub may have stopped between the audit and this.
                    let is_proved = matches!(action, Action::Complete(_))
                        && state.read(|index| index.last_audit(batch.as_str(), runs).is_some());
                    if is_proved {
                        proved(state, runs, batch).await;
                    }
                    let moved = step(state, view, &action, batch).await;
                    moved.map_err(|error| error.to_string())
                }
                Action::Tell(told) => {
                    let told = tell(state, runs, told).await;
                    told.map_err(|error| error.to_string())
                }
                Action::Retry(_, run) => retry(state, run).await,
                Action::Fix(batch, round, tried) => {
                    fix::make_task(state, batch, *round, *tried).await
                }
                Action::Fixed(batch) => fix::mark_fixed(state, runs, batch).await,
                Action::Defer(batch) => fix::defer(state, runs, batch).await,
                Action::Ask(about, why) => fix::ask(state, runs, about, why).await,
                Action::Stop(batch) => {
                    wanted.stops.push(batch.clone());
                    Ok(())
                }
                Action::Merge(task, run) => {
                    wanted.merges.push((branch, task.clone(), run.clone()));
                    Ok(())
                }
                Action::Land(batch, task) => {
                    let landing = (branch, batch.clone(), task.clone());
                    wanted.landings.push(landing);
                    Ok(())
                }
                Action::Dispatch(task) => {
                    wanted.dispatches.push((branch, task.clone()));
                    Ok(())
                }
                Action::Audit(batch, round) => {
                    wanted.audits.push((branch, batch.clone(), *round));
                    Ok(())
                }
            };
            if let Err(error) = moved {
                tracing::error!(
                    milestone = view.milestone.as_str(),
                    ?action,
                    error,
                    "a step of a Batch was not written"
                );
                under.step_at = Some(Instant::now() + RETRY);
            }
        }
    }
    held_up(state, runs, under, &wanted.landings).await;
    if !under.login_waits.is_empty() {
        let free = sign_ins(hub, state).await;
        let batches = all.iter().flat_map(|view| &view.batches);
        let active = batches
            .filter(|batch| batch.status == BatchStatus::Active)
            .map(|batch| &batch.key)
            .collect();
        let proved: Vec<_> = state.read(|index| {
            let proved = index.login_proved(runs).iter();
            proved.map(|(on, auth)| (provider(*on), *auth)).collect()
        });
        under.signed_in(&free, &proved, &active);
        for (_, batch, _) in &wanted.audits {
            // It was cleared if other work of the Batch came between.
            if let Some(wait) = under.login_waits.get(batch) {
                let ((cause, text), subject) =
                    (wait.told.clone(), batch_urn(state.project(), batch));
                said(state, runs, cause, subject, text).await;
            }
        }
    }
    let (dispatches, checkout) = under.starts(wanted);
    if !dispatches.is_empty() {
        let job = dispatch_all(Arc::clone(hub), Arc::clone(state), runs, dispatches);
        under.dispatching = Some(jobs.spawn(job).id());
    }
    if let Some(next) = checkout {
        let (hub, state) = (Arc::clone(hub), Arc::clone(state));
        let (job, audits) = match next {
            ForCheckout::Land(stops, merges, landings) => {
                under.is_woken = false;
                let job = async move {
                    let stops = stop_all(&hub, &state, runs, stops).await;
                    let merges = merge_all(&hub, &state, runs, merges).await;
                    Done::Landed(land_all(state, runs, landings).await || stops || merges)
                };
                (jobs.spawn(job).id(), None)
            }
            ForCheckout::Audit(next) => {
                let batch = next.1.clone();
                let job = jobs.spawn(audit_one(hub, state, runs, next));
                (job.id(), Some(batch))
            }
        };
        under.checkout = Some(Checkout {
            job,
            audits,
            told_at: Instant::now() + RETRY,
        });
    }
    all.iter().any(|view| view.current().is_some())
}

/// Files for each of `landings` that an audit keeps waiting what it waits for,
/// once that took as long as another try would: an auditor may wait hours for
/// its login.
async fn held_up(state: &RepoState, runs: RunsLoaded, under: &Under, landings: &[Landing]) {
    let Some(Checkout {
        audits: Some(audited),
        told_at,
        ..
    }) = &under.checkout
    else {
        return;
    };
    if Instant::now() < *told_at {
        return;
    }
    for (_, _, task) in landings {
        let text = format!(
            "{task} lands once the audit of {audited} is over, as one of them has the main checkout at a time; eawf run list shows its Run"
        );
        let subject = task_urn(state.project(), task).ok();
        said(state, runs, Cause::LandingWaits, subject, text).await;
    }
}

/// Clears each notice of this loop that no longer holds: its Task or Batch has
/// moved on since. With `is_new` those that keep a landing or an audit from
/// being tried go too.
async fn settle(state: &RepoState, runs: RunsLoaded, all: &[View], is_new: bool) {
    let project = state.project();
    let mut standing = BTreeSet::new();
    let mut stands = |cause, subject: Option<Urn>| {
        standing.extend(subject.map(|subject| notice::key(cause, Some(&subject))));
    };
    for view in all {
        for action in decide(view) {
            match action {
                Action::Tell(Told::NotLanded(_, task) | Told::NotProved(_, task)) => {
                    stands(Cause::BatchHeld, task_urn(project, &task).ok());
                }
                Action::Tell(Told::NotStarted(task, _)) | Action::Dispatch(task) => {
                    stands(Cause::DispatchWaits, task_urn(project, &task).ok());
                }
                Action::Audit(batch, _) => {
                    for cause in LOGIN_CAUSES.into_iter().chain([Cause::AuditWaits]) {
                        stands(cause, batch_urn(project, &batch));
                    }
                }
                Action::Land(_, task) => {
                    stands(Cause::LandingWaits, task_urn(project, &task).ok());
                }
                Action::Merge(task, _) => {
                    stands(Cause::LandingConflict, task_urn(project, &task).ok());
                }
                Action::Stop(batch) => stands(Cause::BatchHeld, batch_urn(project, &batch)),
                Action::Activate(_)
                | Action::Complete(_)
                | Action::Retry(..)
                | Action::Fix(..)
                | Action::Fixed(_)
                | Action::Defer(_)
                | Action::Ask(..)
                | Action::Fail(_) => {}
            }
        }
        let active = view.batches.iter();
        for batch in active.filter(|batch| !is_new && batch.status == BatchStatus::Active) {
            stands(Cause::AuditHeld, batch_urn(project, &batch.key));
            for task in &batch.tasks {
                let is_passed_over = task.is_refused && task.guard == Guard::Exclusive;
                if is_passed_over && view.rules.driver == DispatchDriver::Hub {
                    stands(Cause::DispatchWaits, task_urn(project, &task.key).ok());
                }
            }
        }
    }
    // A login keeps others waiting too, whose notices are not this loop's.
    let of_audits: BTreeSet<String> = all
        .iter()
        .flat_map(|view| &view.batches)
        .filter_map(|batch| batch_urn(project, &batch.key))
        .flat_map(|subject| LOGIN_CAUSES.map(|cause| notice::key(cause, Some(&subject))))
        .collect();
    let over: Vec<Notice> = state.read(|index| {
        let filed = index.notices(runs).values();
        filed
            .filter(|notice| {
                CAUSES.iter().any(|cause| cause.as_str() == notice.code)
                    || of_audits.contains(&notice.key)
            })
            .filter(|notice| !standing.contains(&notice.key))
            .cloned()
            .collect()
    });
    for notice in over {
        clear(state, notice, "it waits for this no longer").await;
    }
}

/// Clears `notice` of `state` with `text`; one that stays is logged.
async fn clear(state: &RepoState, notice: Notice, text: &str) {
    let key = notice.key.clone();
    if let Err(error) = notice::clear(state, notice, text.to_owned()).await {
        tracing::error!(notice = key, %error, "the notice was not cleared");
    }
}

/// Files the notice of `cause` about `subject` with `text`, unless it stands
/// with that text.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn say(
    state: &RepoState,
    runs: RunsLoaded,
    cause: Cause,
    subject: Option<Urn>,
    text: String,
) -> Result<(), StoreError> {
    let stands = state.read(|index| {
        notice_of(index, runs, cause, subject.as_ref()).is_some_and(|notice| notice.text == text)
    });
    if stands {
        return Ok(());
    }
    notice::file(state, cause, subject, text).await.map(drop)
}

/// [`say`], with a failure logged. Returns whether the notice stands.
async fn said(
    state: &RepoState,
    runs: RunsLoaded,
    cause: Cause,
    subject: Option<Urn>,
    text: String,
) -> bool {
    let said = say(state, runs, cause, subject, text).await;
    if let Err(error) = &said {
        tracing::error!(%cause, %error, "the notice was not filed");
    }
    said.is_ok()
}

/// Files the notice of `told`.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn tell(state: &RepoState, runs: RunsLoaded, told: &Told) -> Result<(), StoreError> {
    let project = state.project();
    let (cause, subject, text) = match told {
        Told::NotLanded(batch, task) => (
            Cause::BatchHeld,
            task_urn(project, task).ok(),
            format!(
                "{batch} waits: {task} is COMPLETED, but its step landed is missing: the hub landed nothing for it, so the Batch cannot be audited"
            ),
        ),
        Told::NotProved(batch, task) => (
            Cause::BatchHeld,
            task_urn(project, task).ok(),
            format!(
                "{batch} waits: {task} is READY_TO_INTEGRATE, but its step gated is missing: the hub has no commit of it that passed its gates, so it does not land"
            ),
        ),
        Told::NotStarted(task, run) => (
            Cause::DispatchWaits,
            task_urn(project, task).ok(),
            format!(
                "{task} waits: its {run} ended before the worker was at work, and eawf run show {run} says why; correct that, then run eawf run dispatch {task}"
            ),
        ),
    };
    say(state, runs, cause, subject, text).await
}

/// `text`, which a worker, a file or git may have written, on one line that
/// shows each character a terminal would hide or act on, and no longer than
/// [`QUOTED_MAX`].
pub(super) fn shown(text: &str) -> String {
    let mut line = String::new();
    for c in text.trim().chars() {
        if line.len() > QUOTED_MAX {
            line.push_str(" [cut]");
            break;
        }
        match c {
            '\n' | '\r' | '\t' => line.push(' '),
            c if hidden(c) => line.extend(c.escape_unicode()),
            c => line.push(c),
        }
    }
    line
}

/// Moves `batch` as `action` of `view` says, if that is still what
/// [`decide`] says under the repository's mutation guard.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or the record.
async fn step(
    state: &RepoState,
    view: &View,
    action: &Action,
    batch: &BatchKey,
) -> Result<(), StoreError> {
    let (from, to) = if matches!(action, Action::Activate(_)) {
        (BatchStatus::Planned, BatchStatus::Active)
    } else if matches!(action, Action::Fail(_)) {
        (BatchStatus::Active, BatchStatus::Failed)
    } else {
        (BatchStatus::Active, BatchStatus::Completed)
    };
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    let revision = state.read(|index| {
        views(index, runs, state.project(), view.rules)
            .iter()
            .filter(|now| now.milestone == view.milestone)
            .any(|now| decide(now).contains(action))
            .then(|| index.revision(EntityKind::Batch, batch.as_str(), runs))
            .flatten()
    });
    let Some(revision) = revision else {
        return Ok(());
    };
    let key = format!("batch-loop-{batch}-{revision}");
    let asked = json!({"batch": batch, "from": from, "to": to});
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::EntityStatus(EntityStatusSet {
                request: RequestStamp::new(OPERATION, &key, &asked)?,
                entity: StatusMove::Batch(Moved {
                    key: batch.clone(),
                    from,
                    to,
                }),
            }),
        })?
        .await
        .map(drop)
}

/// Makes the Task of the Run `run`, which is FAILED, PLANNED again.
///
/// # Errors
///
/// Returns why that was not written.
async fn retry(state: &RepoState, run: &RunKey) -> Result<(), String> {
    let alone = state.mutating().await;
    task_status::follow(state, &alone, run, RunMove::FixedNext)
        .await
        .map_err(|error| error.to_string())
}

/// Stops each of `batches`. One that cannot be stopped gets a notice.
///
/// Returns whether one is to be tried again.
async fn stop_all(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    runs: RunsLoaded,
    batches: Vec<BatchKey>,
) -> bool {
    let mut waits = false;
    for batch in batches {
        match fix::stop(hub, state, runs, &batch).await {
            Ok(is_over) => waits |= !is_over,
            Err(why) => {
                waits = true;
                let text = format!(
                    "{batch} does not stop yet: {}; the hub tries again by itself",
                    shown(&why)
                );
                let subject = batch_urn(state.project(), &batch);
                said(state, runs, Cause::BatchHeld, subject, text).await;
            }
        }
    }
    waits
}

/// Starts each of `tasks`, whose work does not apply on the branch of its
/// Milestone, over from that branch with the merge of both in its worktree,
/// and makes it PLANNED. One that cannot be merged gets a notice.
///
/// Returns whether one is to be tried again.
async fn merge_all(hub: &Hub, state: &RepoState, runs: RunsLoaded, tasks: Vec<Merge>) -> bool {
    let mut waits = false;
    for (branch, task, run) in tasks {
        if let Err(why) = merge_one(hub, state, runs, &branch, &task, &run).await {
            waits = true;
            let text = format!(
                "{task} conflicts with {}, and its worktree does not get the merge of both yet: {}; the hub tries again by itself",
                shown(&branch),
                shown(&why)
            );
            let subject = task_urn(state.project(), &task).ok();
            said(state, runs, Cause::LandingConflict, subject, text).await;
        }
    }
    waits
}

/// Tells the operator where that is which the worktree of `task` held besides
/// the work of its Run `run`: the commits that the references `kept` have, the
/// changes `saved` as patches and, when it is there, the `folder` of the files
/// that made way.
fn taken_out(
    (task, run): (&TaskKey, &RunKey),
    kept: &[String],
    saved: &[PathBuf],
    folder: &Path,
) -> String {
    let folder = folder
        .is_dir()
        .then(|| shown(&folder.display().to_string()));
    let saved: Vec<String> = saved
        .iter()
        .map(|patch| shown(&patch.display().to_string()))
        .collect();
    let all: Vec<String> = [
        ("commits that no Run made are at", kept),
        ("changes that no commit had are saved in", &saved),
        (
            "files git does not track that stood where the branch has others are in",
            folder.as_slice(),
        ),
    ]
    .into_iter()
    .filter(|(_, places)| !places.is_empty())
    .map(|(what, places)| format!("{what} {}", places.join(" and ")))
    .collect();
    format!(
        "the worktree of {task} starts over from the branch after {run}, and what was done there since is taken out of it: {}; the next worker is told of it, and nothing of it lands by itself",
        all.join(", and ")
    )
}

/// Merges for `task`, whose Run `run` did the proved work, as [`merge_all`]
/// says. What the operator did in the worktree since is kept first.
///
/// # Errors
///
/// Returns why it did not.
async fn merge_one(
    hub: &Hub,
    state: &RepoState,
    runs: RunsLoaded,
    branch: &str,
    task: &TaskKey,
    run: &RunKey,
) -> Result<(), String> {
    let proved = state.read(|index| {
        let way = index.run_way(run.as_str(), runs)?;
        way.gated.as_ref()?.commit.clone()
    });
    let tip = proved.ok_or("its proved commit is not in the log")?;
    let main = state.repo().main_root.clone();
    let path = state.repo().worktree(&task.as_str().to_lowercase());
    let mut gone = true;
    for (one, _) in state.read(|index| runs_of(index, runs, task)) {
        gone &= queue::is_worker_gone(&hub.workers, state.project(), &one).await;
    }
    let folder = state.repo().runtime(RuntimeKind::Recovery);
    let folder = folder.map_err(|error| error.to_string())?;
    let (key, of, root, sha) = (task.clone(), run.clone(), main.clone(), tip.clone());
    let tree = path.clone();
    let looked = blocking(move || {
        let seen = worktree::strays(&root, &tree, (&key, &of), sha.as_str(), gone)
            .map_err(|error| error.to_string())?;
        let saved = recovery::save_strays(&folder, (&key, &of), &seen)?;
        let kept = worktree::stray_refs(&root, &key).map_err(|error| error.to_string())?;
        Ok::<_, String>((seen, kept, saved))
    });
    let (seen, kept, saved) = looked.await??;
    let aside = worktree::kept_folder(&path, run);
    let subject = queue::run_urn(state.project(), run).ok();
    // Before the worktree loses it, as a hub that stops then tells nobody. A
    // later call may find a part of it only, and names all there is.
    if seen.kept.is_some() || !(seen.changed.is_empty() && seen.staged.is_empty()) {
        let text = taken_out((task, run), &kept, &saved, &aside);
        say(state, runs, Cause::WorkKept, subject.clone(), text)
            .await
            .map_err(|error| error.to_string())?;
    }
    let (key, of, on) = (task.clone(), run.clone(), branch.to_owned());
    let moved = blocking(move || {
        worktree::merge_again(&main, &path, (&key, &of), tip.as_str(), &on, &seen, gone)
    });
    let moved = moved.await?.map_err(|error| error.to_string())?;
    if !moved.is_empty() {
        let text = taken_out((task, run), &kept, &saved, &aside);
        said(state, runs, Cause::WorkKept, subject, text).await;
    }
    retry(state, run).await
}

/// Dispatches each of `tasks`, a Task beside the branch of its Milestone, one
/// after another, so the first is the first in the admission queue. A Task
/// that waits gets a notice that says why.
async fn dispatch_all(
    hub: Arc<Hub>,
    state: Arc<RepoState>,
    runs: RunsLoaded,
    tasks: Vec<(String, TaskKey)>,
) -> Done {
    let mut refused = Vec::new();
    for (branch, task) in tasks {
        let Err(NotStarted { why, is_lasting }) =
            dispatch(&hub, &state, runs, &branch, &task).await
        else {
            continue;
        };
        if is_lasting {
            match ask_about(&state, runs, &task, &why).await {
                Ok(()) => continue,
                Err(error) => {
                    tracing::error!(task = task.as_str(), error, "the question was not opened");
                }
            }
        }
        let text = format!("{task} waits for a worker: {}", shown(&why));
        let subject = task_urn(state.project(), &task).ok();
        said(&state, runs, Cause::DispatchWaits, subject, text).await;
        refused.push(task);
    }
    Done::Dispatched(refused)
}

/// Asks the operator about `task`, for which no Run can be made, as `why`
/// says.
///
/// # Errors
///
/// Returns why the question was not opened.
async fn ask_about(
    state: &RepoState,
    runs: RunsLoaded,
    task: &TaskKey,
    why: &str,
) -> Result<(), String> {
    let about = state.read(|index| {
        let EntityRow::Task(row) = index.row(EntityKind::Task, task.as_str())? else {
            return None;
        };
        Some(fix::refused(index, runs, row.batch.as_ref()?, task).1)
    });
    let about = about.ok_or("its Batch is not in the log")?;
    fix::ask(state, runs, &about, &[Why::Refused(why.to_owned())]).await
}

/// Why no Run was made for a Task that waits for one.
#[derive(Debug)]
struct NotStarted {
    /// The reason, with what to do.
    why: String,
    /// Whether every other try would be refused for the same reason.
    is_lasting: bool,
}

impl From<String> for NotStarted {
    fn from(why: String) -> Self {
        Self {
            why,
            is_lasting: false,
        }
    }
}

/// Dispatches `task`, whose work lands on `branch`.
///
/// # Errors
///
/// Returns why no Run was made for a Task that waits for one.
async fn dispatch(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    runs: RunsLoaded,
    branch: &str,
    task: &TaskKey,
) -> Result<(), NotStarted> {
    let repo = state.repo();
    let main = repo.main_root.clone();
    // A new worktree starts at what the main checkout has checked out.
    if !repo.worktree(&task.as_str().to_lowercase()).exists() {
        let (main, branch) = (main.clone(), branch.to_owned());
        blocking(move || on_branch(&main, &branch)).await??;
    }
    let last = state.read(|index| runs_of(index, runs, task)).pop();
    let after = last.map_or_else(|| "none".to_owned(), |(run, _)| run.to_string());
    let asked = TaskDispatchParams {
        cwd: main,
        task: task.clone(),
        // The same as long as the Task has no new Run, so a repeat is none.
        idempotency_key: format!("batch-loop-{task}-after-{after}"),
    };
    let params = serde_json::to_value(&asked).map_err(|error| error.to_string())?;
    let call = Call {
        hub: Arc::clone(hub),
        params,
    };
    let answer = hub
        .dispatch
        .call(DISPATCH, call)
        .await
        .map_err(|error| format!("{error:?}"))?;
    if let Some(errors) = refusals(&answer)? {
        let waits = state.read(|index| task_status(index, task, runs)) == Some(TaskStatus::Planned);
        // A guard that shut meanwhile, or a Run that waits for memory.
        let is_moot = |error: &DomainError| error.code == ErrorCode::TransitionGuardFailed;
        if !waits || errors.iter().all(is_moot) {
            return Ok(());
        }
        let told: Vec<String> = errors
            .iter()
            .map(|error| format!("{}; {}", error.message, error.remediation))
            .collect();
        return Err(NotStarted {
            why: told.join("; "),
            is_lasting: errors
                .iter()
                .any(|error| error.guard.as_deref() == Some(PACKET_SIZE)),
        });
    }
    let answer: TaskDispatchAnswer =
        serde_json::from_value(answer).map_err(|error| error.to_string())?;
    match answer.dispatch {
        Dispatch::Run(_) => Ok(()),
        Dispatch::Session(fallback) => {
            let cause = serde_json::to_value(fallback.cause).unwrap_or_default();
            let why = format!(
                "no provider can take it ({}), so it is left to your session; sign in to a provider, or answer the login question that eawf question list shows, and the hub starts it",
                cause.as_str().unwrap_or("unknown")
            );
            Err(why.into())
        }
    }
}

/// The refusals of `answer`; `None` when it is no refusal.
///
/// # Errors
///
/// Returns the message of refusals that cannot be read.
fn refusals(answer: &Value) -> Result<Option<Vec<DomainError>>, String> {
    if answer["status"] != "refused" {
        return Ok(None);
    }
    serde_json::from_value(answer["errors"].clone())
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Checks that the checkout `main` has `branch` checked out.
///
/// # Errors
///
/// Returns what it has instead, and why it cannot be told.
fn on_branch(main: &Path, branch: &str) -> Result<(), String> {
    let found = head_branch(main).map_err(|error| error.to_string())?;
    if found.as_deref() == Some(branch) {
        return Ok(());
    }
    Err(format!(
        "its work starts from {branch}, and the main checkout has {} checked out; check out {branch}",
        found.as_deref().unwrap_or("no branch")
    ))
}

/// The branch the checkout `main` has checked out; `None` for none.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot tell.
fn head_branch(main: &Path) -> Result<Option<String>, GitError> {
    let args = ["rev-parse", "--symbolic-full-name", "HEAD"];
    let output = eawf_git::closed(main, &args, CALL_LIMIT)?;
    if !output.status.success() {
        return Err(failed(&args, &output));
    }
    let name = String::from_utf8_lossy(&output.stdout);
    Ok(name.trim().strip_prefix("refs/heads/").map(str::to_owned))
}

/// The error of the git call `args` that ended with `output`.
fn failed(args: &[&str], output: &std::process::Output) -> GitError {
    GitError::Failed {
        command: args.join(" "),
        status: output.status.to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

/// Runs `work`, which starts programs or reads files, off the async threads.
///
/// # Errors
///
/// Returns the message of its panic.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())
}

/// Why a Task did not land.
#[derive(Debug, thiserror::Error)]
enum NotLanded {
    /// The landing was refused.
    #[error(transparent)]
    Refused(#[from] LandError),
    /// The Task did not start on its Milestone's branch, so commits of another
    /// one would land with it.
    #[error("it started at {start}, which is not on {branch}")]
    Elsewhere {
        /// The commit it started at.
        start: String,
        /// The branch of its Milestone.
        branch: String,
    },
    /// The log did not take a record.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A step of the hub itself failed.
    #[error("the landing did not finish: {0}")]
    Internal(String),
}

impl NotLanded {
    /// What the operator does about it, for work that lands on `branch`.
    fn remedy(&self, branch: &str) -> String {
        let refused = match self {
            Self::Refused(refused) => refused,
            Self::Elsewhere { .. } => return format!("bring that commit onto {branch}"),
            Self::Store(_) | Self::Internal(_) => {
                return "run eawf doctor if this stays".to_owned();
            }
        };
        match refused {
            LandError::GitTooOld { .. } => "install git 2.40 or later".to_owned(),
            LandError::BranchMismatch { .. } => format!("check out {branch} there"),
            LandError::Busy { .. } => "finish that operation or abort it".to_owned(),
            LandError::Dirty { .. } => "commit these changes or take them back".to_owned(),
            LandError::UntrackedInWay { .. } => "move these files away".to_owned(),
            LandError::MergeCommit { .. } => {
                "a Task branch may hold no merge commit, so bring this work onto the branch yourself"
                    .to_owned()
            }
            // Its Task is FAILED then and the fix loop goes on with it.
            LandError::Conflict { .. } | LandError::Raced { .. } => "nothing is to be done".to_owned(),
            LandError::File { .. } => "correct the access to that file".to_owned(),
            LandError::Unfinished { .. } => "do what it says".to_owned(),
            LandError::Git(_) => "correct what git says".to_owned(),
        }
    }
}

/// Lands each of `tasks`, a Task of a Batch beside the branch of its
/// Milestone, one after another. One that is refused gets a notice with the
/// cause and the remedy, and the next one is tried all the same.
///
/// Returns whether one is to be tried again.
async fn land_all(
    state: Arc<RepoState>,
    runs: RunsLoaded,
    tasks: Vec<(String, BatchKey, TaskKey)>,
) -> bool {
    let mut waits = false;
    for (branch, batch, task) in tasks {
        let Err(refused) = land_one(&state, runs, &branch, &batch, &task).await else {
            continue;
        };
        let code = if let NotLanded::Refused(refused) = &refused {
            format!("{}: ", refused.code())
        } else {
            String::new()
        };
        let text = format!(
            "{code}{task} does not land on {}: {}; {}",
            shown(&branch),
            shown(&refused.to_string()),
            shown(&refused.remedy(&branch)),
        );
        let subject = task_urn(state.project(), &task).ok();
        waits = true;
        said(&state, runs, Cause::LandingWaits, subject, text).await;
    }
    waits
}

/// Lands the proved commit of `task` of `batch` on `branch`, journals it and
/// makes the Task COMPLETED. A landing that is journalled already only moves
/// the Task, and one the branch has already is journalled as it is. Work that
/// conflicts with the branch makes the Task FAILED, with the error on its Run.
///
/// # Errors
///
/// Returns why the Task did not land or its landing was not recorded.
async fn land_one(
    state: &Arc<RepoState>,
    runs: RunsLoaded,
    branch: &str,
    batch: &BatchKey,
    task: &TaskKey,
) -> Result<(), NotLanded> {
    let found = state.read(|index| {
        let step = index.last_steps(batch.as_str(), runs)?.get(task.as_str())?;
        let waits = task_status(index, task, runs) == Some(TaskStatus::ReadyToIntegrate);
        let start = index
            .task_start(batch.as_str(), task.as_str(), runs)
            .cloned();
        waits.then(|| (step.run.clone(), step.step.clone(), start))
    });
    let Some((Some(run), step, start)) = found else {
        return Ok(());
    };
    if let BatchStepDone::Gated(gated) = step {
        let Some(source) = gated.commit.filter(|_| gated.passed) else {
            return Ok(());
        };
        let (main, on) = (state.repo().main_root.clone(), branch.to_owned());
        let key = task.clone();
        let landed = blocking(move || {
            let base = started(&main, &on, source.as_str(), start)?;
            land::land(&main, &on, &key, source.as_str(), &base).map_err(NotLanded::from)
        })
        .await
        .map_err(NotLanded::Internal)?;
        let landed = match landed {
            Err(NotLanded::Refused(error @ LandError::Conflict { .. })) => {
                return Ok(conflicted(state, runs, &run, &error).await?);
            }
            landed => landed?,
        };
        let id = |sha: String| {
            ObjectId::try_from(sha).map_err(|error| NotLanded::Internal(error.to_string()))
        };
        let landed = BatchStepDone::Landed(LandedRef {
            sha: id(landed.sha)?,
            source: id(landed.source)?,
            onto: id(landed.onto)?,
        });
        let (task, run) = (Some(task.clone()), Some(run.clone()));
        journal::append(state, batch.clone(), task, run, landed).await?;
        // New work landed, so an audit may come to a verdict again.
        let subject = batch_urn(state.project(), batch);
        let held =
            state.read(|index| notice_of(index, runs, Cause::AuditHeld, subject.as_ref()).cloned());
        if let Some(held) = held {
            clear(state, held, "new work landed").await;
        }
    }
    let alone = state.mutating().await;
    task_status::follow(state, &alone, &run, RunMove::Landed).await?;
    Ok(())
}

/// Records on `run` that its proved work does not apply on the branch, as
/// `error` says, and makes its Task FAILED. The error of an earlier call that
/// stopped before the move is not written again.
///
/// # Errors
///
/// Returns the store's refusal of a record.
async fn conflicted(
    state: &RepoState,
    runs: RunsLoaded,
    run: &RunKey,
    error: &LandError,
) -> Result<(), StoreError> {
    let is_told = state.read(|index| {
        index
            .run_way(run.as_str(), runs)
            .and_then(|way| way.error.as_ref())
            .is_some_and(|(code, _)| code == LAND_CONFLICT)
    });
    if !is_told {
        let body = Body::RunError(RunError {
            run: run.clone(),
            code: LAND_CONFLICT.to_owned(),
            class: ErrorSide::Hub,
            message: shown(&error.to_string()),
            diagnostic_ref: None,
        });
        let record = NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body,
        };
        state.submit(record)?.await?;
    }
    let alone = state.mutating().await;
    task_status::follow(state, &alone, run, RunMove::Conflicted).await
}

/// The commit of `branch` of the checkout `main` that the work up to `source`
/// started at: `start`, or where the two parted when it was not journalled.
///
/// # Errors
///
/// Returns [`NotLanded::Elsewhere`] when `start` is not on the branch, and the
/// [`GitError`] of a git that cannot tell.
fn started(
    main: &Path,
    branch: &str,
    source: &str,
    start: Option<ObjectId>,
) -> Result<String, NotLanded> {
    let refused = |error: GitError| NotLanded::Refused(LandError::Git(error));
    let on = format!("refs/heads/{branch}");
    let Some(start) = start else {
        let args = ["merge-base", on.as_str(), source];
        let output = eawf_git::closed(main, &args, CALL_LIMIT).map_err(refused)?;
        if !output.status.success() {
            return Err(refused(failed(&args, &output)));
        }
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    };
    let args = ["merge-base", "--is-ancestor", start.as_str(), on.as_str()];
    let output = eawf_git::closed(main, &args, CALL_LIMIT).map_err(refused)?;
    match output.status.code() {
        Some(0) => Ok(start.as_str().to_owned()),
        Some(1) => Err(NotLanded::Elsewhere {
            start: start.as_str().to_owned(),
            branch: branch.to_owned(),
        }),
        _ => Err(refused(failed(&args, &output))),
    }
}

/// Audits `batch` in the round given, at the head of `branch`. Without a
/// verdict the Batch waits for the next try, or for the operator when one
/// would end the same way; a notice says which and why.
async fn audit_one(
    hub: Arc<Hub>,
    state: Arc<RepoState>,
    runs: RunsLoaded,
    (branch, batch, round): Audit,
) -> Done {
    let before = sign_ins(&hub, &state).await;
    let known = state.read(|index| index.login_refused(runs).clone());
    let tries = || state.read(|index| audit::tries(index, runs, &batch, round));
    let tried = tries();
    let why = match audited(&hub, &state, &branch, &batch, round).await {
        Ok(()) => {
            proved(&state, runs, &batch).await;
            return Done::Audited(batch, Again::No);
        }
        Err(error) => {
            if let AuditError::Unreadable { why, .. } = &error {
                let number =
                    state.read(|index| fix::unreadable(index, runs, &batch, round.get()).1);
                let about = About::Unreadable(batch.clone(), round.get(), number);
                let why = [Why::Unreadable(shown(why))];
                match fix::ask(&state, runs, &about, &why).await {
                    Ok(()) => return Done::Audited(batch, Again::No),
                    Err(error) => {
                        tracing::error!(error, "the question about an audit was not opened")
                    }
                }
            }
            error
        }
    };
    let login = if let AuditError::LoginMissing { .. } = &why {
        Some(Cause::LoginMissing)
    } else if let AuditError::OutOfMoves { .. } = &why {
        Some(Cause::RateLimited)
    } else {
        None
    };
    let again = if let Some(cause) = login {
        let by: Vec<Provider> = state.read(|index| {
            let new = index.login_refused(runs).difference(&known);
            new.filter_map(|run| index.launched_on(run, runs))
                .map(provider)
                .collect()
        });
        let refused = before.iter().filter(|(provider, ..)| by.contains(provider));
        Again::Login(LoginWait {
            refused: refused.copied().collect(),
            before,
            at: Instant::now() + RETRY_MAX,
            told: (cause, why.to_string()),
        })
    } else {
        again(&state, runs, &why, tries() > tried)
    };
    let subject = batch_urn(state.project(), &batch);
    let is_told = matches!(why, AuditError::Gates { .. });
    let (cause, next) = match again {
        // The notice of the gates or of the login says why already.
        Again::Slower if is_told => {
            waits_otherwise(&state, runs, subject.as_ref()).await;
            return Done::Audited(batch, again);
        }
        Again::Login(_) => {
            waits_otherwise(&state, runs, subject.as_ref()).await;
            return Done::Audited(batch, again);
        }
        Again::No => (
            Cause::AuditHeld,
            "the hub audits it again after a restart or once new work landed",
        ),
        Again::Later | Again::Slower => (Cause::AuditWaits, "the hub tries again by itself"),
    };
    let own = state.read(|index| {
        let AuditError::NotDecided(run) = &why else {
            return None;
        };
        index.run_way(run.as_str(), runs)?.error.clone()
    });
    let own = own.map_or_else(String::new, |(code, message)| {
        if message.starts_with(&code) {
            format!(": {message}")
        } else {
            format!(": {code}: {message}")
        }
    });
    let text = format!(
        "{batch} has no verdict of its audit: {}; {next}",
        shown(&format!("{why}{own}"))
    );
    said(&state, runs, cause, subject, text).await;
    Done::Audited(batch, again)
}

/// Clears the notice that the audit of the Batch `subject` waits, as another
/// one says what it waits for now.
async fn waits_otherwise(state: &RepoState, runs: RunsLoaded, subject: Option<&Urn>) {
    let told = state.read(|index| notice_of(index, runs, Cause::AuditWaits, subject).cloned());
    if let Some(told) = told {
        clear(state, told, "the audit waits for something else now").await;
    }
}

/// Audits the round `round` of `batch` at the head of `branch`.
///
/// # Errors
///
/// As [`audit::audit`], and [`AuditError::Unknown`] when there is no such
/// branch.
async fn audited(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    branch: &str,
    batch: &BatchKey,
    round: NonZeroU32,
) -> Result<(), AuditError> {
    let (main, reference) = (
        state.repo().main_root.clone(),
        format!("refs/heads/{branch}"),
    );
    let head = blocking(move || eawf_git::repo::branch_commit(&main, &reference, CALL_LIMIT))
        .await
        .map_err(AuditError::Internal)??
        .ok_or_else(|| AuditError::Unknown {
            batch: batch.clone(),
            what: "commit on the branch of its Milestone",
        })?;
    let head = ObjectId::try_from(head).map_err(|error| AuditError::Internal(error.to_string()))?;
    audit::audit(hub, state, batch, round, &head)
        .await
        .map(drop)
}

/// Whether the audit that gave `error`, which is not about a login, is tried
/// again by itself: not when another one would end the same way or the operator
/// stopped it. `is_costly` says that the try made a Run, which every next one
/// may do again.
fn again(state: &RepoState, runs: RunsLoaded, error: &AuditError, is_costly: bool) -> Again {
    match error {
        AuditError::Unreadable { .. }
        | AuditError::TooLarge(_)
        | AuditError::Worktree(WorktreeError::Changed { .. } | WorktreeError::Redirected { .. })
        | AuditError::Gates {
            error: GateError::Cancelled { .. },
            ..
        } => Again::No,
        AuditError::NotDecided(run)
            if state.read(|index| run_status(index, run, runs)) == Some(RunStatus::Cancelled) =>
        {
            Again::No
        }
        AuditError::Gates { .. } => Again::Slower,
        AuditError::NoTask(_)
        | AuditError::NotActive(_)
        | AuditError::NotLanded { .. }
        | AuditError::Unknown { .. }
        | AuditError::Worktree(_)
        | AuditError::Git(_)
        | AuditError::LoginMissing { .. }
        | AuditError::NotStarted(_)
        | AuditError::NotDecided(_)
        | AuditError::OutOfMoves { .. }
        | AuditError::Store(_)
        | AuditError::Internal(_) => {
            if is_costly {
                Again::Slower
            } else {
                Again::Later
            }
        }
    }
}

/// Clears the notices that the gates of a Task of `batch` gave no result: an
/// audit that came to a verdict ran them all.
async fn proved(state: &RepoState, runs: RunsLoaded, batch: &BatchKey) {
    let ran: Vec<Notice> = state.read(|index| {
        let tasks = index.batch_tasks(batch.as_str()).iter();
        tasks
            .filter_map(|task| {
                let subject = task_urn(state.project(), task).ok();
                notice_of(index, runs, Cause::GatesNotRun, subject.as_ref()).cloned()
            })
            .collect()
    });
    for notice in ran {
        clear(state, notice, "the gates ran in the audit of the Batch").await;
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_store::record::{Payload, Record, UtcMillis};

    use super::*;
    use crate::scheduler::fix::Pick;

    type TestResult = Result<(), Box<dyn Error>>;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER_SHA: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const AT: &str = "2027-01-14T09:12:40.118Z";

    /// A Task of the status given that nothing holds back.
    fn task(number: u32, status: TaskStatus) -> Result<TaskView, Box<dyn Error>> {
        Ok(TaskView {
            key: format!("ABC-{number:04}").parse()?,
            status,
            exclusive: false,
            guard: Guard::Open,
            is_refused: false,
            refusal: Answer::None,
            stopped: None,
            is_proved: false,
            has_landed: status == TaskStatus::Completed,
            failure: None,
            told: Vec::new(),
        })
    }

    fn proved_task(number: u32) -> Result<TaskView, Box<dyn Error>> {
        Ok(TaskView {
            is_proved: true,
            ..task(number, TaskStatus::ReadyToIntegrate)?
        })
    }

    fn batch(
        number: u32,
        status: BatchStatus,
        tasks: Vec<TaskView>,
    ) -> Result<BatchView, Box<dyn Error>> {
        Ok(BatchView {
            key: format!("BAT-{number:04}").parse()?,
            status,
            tasks,
            audit: None,
            failure: None,
            has_findings: false,
            unreadable: Answer::None,
            is_stopping: false,
            is_stopped: false,
            is_audit_held: false,
            told: Vec::new(),
        })
    }

    fn view(batches: Vec<BatchView>) -> Result<View, Box<dyn Error>> {
        Ok(View {
            milestone: "MLS-0001".parse()?,
            branch: Some("feature/abc".to_owned()),
            rules: rules_of(DispatchDriver::Hub),
            trip: Trip::No,
            batches,
        })
    }

    fn rules_of(driver: DispatchDriver) -> Rules {
        Rules {
            driver,
            limits: Limits::default(),
        }
    }

    fn question() -> Result<QuestionKey, Box<dyn Error>> {
        Ok("ACT-0001".parse()?)
    }

    /// A FAILED Task after RUN-00000001, with what holds and was answered.
    fn failed_task(number: u32, why: Vec<Why>, answer: Answer) -> Result<TaskView, Box<dyn Error>> {
        Ok(TaskView {
            failure: Some(Failure {
                run: "RUN-00000001".parse()?,
                why,
                answer,
                is_conflict: false,
            }),
            ..task(number, TaskStatus::Failed)?
        })
    }

    /// What is decided for one ACTIVE Batch of `tasks`.
    fn decided(tasks: Vec<TaskView>) -> Result<Vec<Action>, Box<dyn Error>> {
        Ok(decide(&view(vec![batch(1, BatchStatus::Active, tasks)?])?))
    }

    fn land(number: u32) -> Result<Action, Box<dyn Error>> {
        let task = format!("ABC-{number:04}");
        Ok(Action::Land("BAT-0001".parse()?, task.parse()?))
    }

    fn start(number: u32) -> Result<Action, Box<dyn Error>> {
        Ok(Action::Dispatch(format!("ABC-{number:04}").parse()?))
    }

    fn audited(round: u32, passed: bool, is_stale: bool) -> Option<Audited> {
        Some(Audited {
            round,
            passed,
            is_stale,
        })
    }

    fn round(number: u32) -> Result<Action, Box<dyn Error>> {
        let number = NonZeroU32::new(number).ok_or("no round")?;
        Ok(Action::Audit("BAT-0001".parse()?, number))
    }

    #[test]
    fn batch_decide_activates_the_first_batch_that_is_not_over_when_none_is_active() -> TestResult {
        use BatchStatus::{Active, Cancelled, Completed, Planned};
        let activate = |number: u32| -> Result<Vec<Action>, Box<dyn Error>> {
            Ok(vec![Action::Activate(format!("BAT-{number:04}").parse()?)])
        };
        let of = |statuses: &[BatchStatus]| -> Result<Vec<Action>, Box<dyn Error>> {
            let batches = (1..).zip(statuses);
            let batches = batches
                .map(|(number, status)| {
                    batch(number, *status, vec![task(number, TaskStatus::Claimed)?])
                })
                .collect::<Result<_, _>>()?;
            Ok(decide(&view(batches)?))
        };
        assert_eq!(of(&[Planned, Planned])?, activate(1)?);
        assert_eq!(of(&[Completed, Cancelled, Planned, Planned])?, activate(3)?);
        assert_eq!(of(&[Active, Planned])?, []);
        assert_eq!(of(&[Completed, Completed])?, []);
        assert_eq!(of(&[])?, []);
        // A Batch that a host lands is not passed over.
        assert_eq!(of(&[BatchStatus::Merging, Planned])?, []);
        // One that was stopped holds the others until a plan follows.
        assert_eq!(of(&[BatchStatus::Failed, Planned])?, activate(2)?);
        let mut stopped = batch(1, BatchStatus::Failed, Vec::new())?;
        stopped.is_stopped = true;
        let next = batch(2, Planned, vec![task(2, TaskStatus::Planned)?])?;
        assert_eq!(decide(&view(vec![stopped, next])?), []);
        Ok(())
    }

    #[test]
    fn batch_decide_does_nothing_while_nothing_is_ready() -> TestResult {
        let shut = TaskView {
            guard: Guard::Shut("it depends on ABC-0001".to_owned()),
            ..task(3, TaskStatus::Planned)?
        };
        let tasks = vec![
            task(1, TaskStatus::Running)?,
            task(2, TaskStatus::Claimed)?,
            shut,
            task(4, TaskStatus::Completed)?,
            task(5, TaskStatus::Draft)?,
            task(6, TaskStatus::Deferred)?,
        ];
        assert_eq!(decided(tasks)?, []);
        Ok(())
    }

    #[test]
    fn batch_decide_dispatches_each_ready_task_in_order_and_twice_the_same() -> TestResult {
        let shut = TaskView {
            guard: Guard::Shut("its claim is taken".to_owned()),
            ..task(2, TaskStatus::Planned)?
        };
        let tasks = vec![
            task(3, TaskStatus::Planned)?,
            shut,
            task(1, TaskStatus::Planned)?,
            proved_task(4)?,
        ];
        let view = view(vec![batch(1, BatchStatus::Active, tasks)?])?;
        let first = decide(&view);
        assert_eq!(first, [land(4)?, start(3)?, start(1)?]);
        assert_eq!(decide(&view), first);
        Ok(())
    }

    #[test]
    fn batch_decide_leaves_a_cancelled_task_to_the_operator() -> TestResult {
        let cancelled = TaskView {
            stopped: Some(Stopped::Cancelled("RUN-00000001".parse()?)),
            ..task(1, TaskStatus::Planned)?
        };
        assert_eq!(
            decided(vec![cancelled, task(2, TaskStatus::Planned)?])?,
            [start(2)?]
        );
        Ok(())
    }

    #[test]
    fn batch_decide_tells_of_a_run_that_did_not_start_and_makes_no_other() -> TestResult {
        let run: RunKey = "RUN-00000001".parse()?;
        let stopped = TaskView {
            stopped: Some(Stopped::NotStarted(run.clone())),
            ..task(1, TaskStatus::Planned)?
        };
        let told = Action::Tell(Told::NotStarted("ABC-0001".parse()?, run));
        assert_eq!(
            decided(vec![stopped, task(2, TaskStatus::Planned)?])?,
            [told, start(2)?]
        );
        Ok(())
    }

    #[test]
    fn batch_decide_goes_on_beside_a_failed_task_and_closes_no_batch_with_one() -> TestResult {
        let failed = task(1, TaskStatus::Failed)?;
        assert_eq!(
            decided(vec![failed.clone(), task(2, TaskStatus::Planned)?])?,
            [start(2)?]
        );
        let mut held = batch(
            1,
            BatchStatus::Active,
            vec![failed, task(2, TaskStatus::Completed)?],
        )?;
        held.audit = audited(1, true, false);
        let next = batch(2, BatchStatus::Planned, vec![task(3, TaskStatus::Planned)?])?;
        assert_eq!(decide(&view(vec![held, next])?), []);
        Ok(())
    }

    #[test]
    fn batch_decide_runs_an_exclusive_task_alone_and_lets_none_pass_it() -> TestResult {
        let exclusive = |number, guard| -> Result<TaskView, Box<dyn Error>> {
            Ok(TaskView {
                exclusive: true,
                guard,
                ..task(number, TaskStatus::Planned)?
            })
        };
        let plain = |number| task(number, TaskStatus::Planned);
        // First in order it runs, and the rest waits.
        assert_eq!(
            decided(vec![exclusive(1, Guard::Open)?, plain(2)?])?,
            [start(1)?]
        );
        // Behind another it waits for that one, and holds back those after it.
        assert_eq!(
            decided(vec![plain(1)?, exclusive(2, Guard::Open)?, plain(3)?])?,
            [start(1)?]
        );
        let running = task(1, TaskStatus::Running)?;
        assert_eq!(
            decided(vec![running, exclusive(2, Guard::Exclusive)?, plain(3)?])?,
            []
        );
        // One that waits for something else keeps nobody waiting.
        let shut = Guard::Shut("it depends on ABC-0003".to_owned());
        assert_eq!(
            decided(vec![exclusive(1, shut)?, plain(2)?, plain(3)?])?,
            [start(2)?, start(3)?]
        );
        Ok(())
    }

    #[test]
    fn batch_decide_tries_a_landing_that_waits_again_beside_other_work() -> TestResult {
        let waits = TaskView {
            told: vec!["ABC-0001 does not land".to_owned()],
            ..proved_task(1)?
        };
        assert_eq!(
            decided(vec![waits, task(2, TaskStatus::Planned)?])?,
            [land(1)?, start(2)?]
        );
        Ok(())
    }

    #[test]
    fn batch_decide_lands_no_work_unproved_or_in_conflict() -> TestResult {
        let mut conflict = failed_task(1, Vec::new(), Answer::None)?;
        if let Some(failure) = &mut conflict.failure {
            failure.is_conflict = true;
        }
        let unproved = task(2, TaskStatus::ReadyToIntegrate)?;
        let told = Told::NotProved("BAT-0001".parse()?, unproved.key.clone());
        let merge = Action::Merge(conflict.key.clone(), "RUN-00000001".parse()?);
        assert_eq!(
            decided(vec![conflict, unproved])?,
            [Action::Tell(told), merge]
        );
        Ok(())
    }

    #[test]
    fn fix_loop_decides_what_follows_a_failed_task_beside_the_others() -> TestResult {
        let (key, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let why = || vec![Why::Runs(3)];
        let about = About::Task("BAT-0001".parse()?, key.clone(), run.clone());
        let again = Action::Retry(key, run);
        for (why, answer, expected) in [
            (Vec::new(), Answer::None, Some(again.clone())),
            (why(), Answer::None, Some(Action::Ask(about, why()))),
            (why(), Answer::Waits(question()?), None),
            (why(), Answer::Given(Pick::Again), Some(again)),
        ] {
            let failed = failed_task(1, why, answer.clone())?;
            let mut expected: Vec<Action> = expected.into_iter().collect();
            expected.push(start(2)?);
            let now = decided(vec![failed, task(2, TaskStatus::Planned)?])?;
            assert_eq!(now, expected, "{answer:?}");
        }
        Ok(())
    }

    /// The effort is that of the whole Batch, so one answer is enough.
    #[test]
    fn fix_limits_ask_about_the_effort_of_a_batch_once_at_a_time() -> TestResult {
        let failed = |number, why, answer| failed_task(number, why, answer);
        let ask = |number: u32, why: Vec<Why>| -> Result<Action, Box<dyn Error>> {
            let task = format!("ABC-{number:04}").parse()?;
            let about = About::Task("BAT-0001".parse()?, task, "RUN-00000001".parse()?);
            Ok(Action::Ask(about, why))
        };
        let effort = || vec![Why::Effort(25)];
        let both = || vec![Why::Runs(3), Why::Effort(25)];
        let now = decided(vec![
            failed(1, effort(), Answer::None)?,
            failed(2, effort(), Answer::None)?,
        ])?;
        assert_eq!(now, [ask(1, effort())?]);
        // One that is asked about anyway names the effort, too.
        let now = decided(vec![
            failed(1, effort(), Answer::None)?,
            failed(2, both(), Answer::None)?,
        ])?;
        assert_eq!(now, [ask(2, both())?]);
        let tasks = vec![
            failed(1, effort(), Answer::None)?,
            failed(2, effort(), Answer::Waits(question()?))?,
        ];
        assert_eq!(decided(tasks.clone())?, []);
        let batch = batch(1, BatchStatus::Active, tasks)?;
        let lines = waits(&Trip::No, &batch, DispatchDriver::Hub);
        assert!(
            lines[0].starts_with("ABC-0001 is FAILED and first waits for your answer to ACT-0001"),
            "{lines:?}"
        );
        // With that answered, the next one is asked about.
        let now = decided(vec![
            failed(1, effort(), Answer::None)?,
            failed(2, effort(), Answer::Given(Pick::Again))?,
        ])?;
        let retry = Action::Retry("ABC-0002".parse()?, "RUN-00000001".parse()?);
        assert_eq!(now, [retry, ask(1, effort())?]);
        Ok(())
    }

    #[test]
    fn fix_limits_hold_no_other_task_for_one_that_cannot_start() -> TestResult {
        for (answer, is_tried) in [
            (Answer::Waits(question()?), false),
            (Answer::Given(Pick::Stop), false),
            (Answer::Given(Pick::Again), true),
        ] {
            let mut alone = task(1, TaskStatus::Planned)?;
            alone.exclusive = true;
            alone.refusal = answer.clone();
            let expected = if is_tried { start(1)? } else { start(2)? };
            let now = decided(vec![alone, task(2, TaskStatus::Planned)?])?;
            assert_eq!(now, [expected], "{answer:?}");
        }
        Ok(())
    }

    #[test]
    fn fix_limits_stop_a_batch_before_anything_else_of_it() -> TestResult {
        let key: BatchKey = "BAT-0001".parse()?;
        let open = vec![
            task(1, TaskStatus::Completed)?,
            task(2, TaskStatus::Planned)?,
            proved_task(3)?,
        ];
        let over = vec![
            task(1, TaskStatus::Completed)?,
            task(2, TaskStatus::Dropped)?,
        ];
        for (tasks, expected) in [(open, Action::Stop(key.clone())), (over, Action::Fail(key))] {
            let mut batch = batch(1, BatchStatus::Active, tasks)?;
            batch.is_stopping = true;
            assert_eq!(decide(&view(vec![batch])?), [expected]);
        }
        Ok(())
    }

    #[test]
    fn fix_trips_hold_the_next_batch_and_nothing_of_the_one_at_work() -> TestResult {
        let why = || vec![Why::Overspent];
        let ask = Action::Ask(About::Trip("MLS-0001".parse()?, 2), why());
        let mut active = view(vec![batch(
            1,
            BatchStatus::Active,
            vec![task(1, TaskStatus::Planned)?],
        )?])?;
        active.trip = Trip::Due(2, why());
        assert_eq!(decide(&active), [start(1)?, ask.clone()]);
        let mut planned = view(vec![batch(1, BatchStatus::Planned, Vec::new())?])?;
        planned.trip = Trip::Due(2, why());
        assert_eq!(decide(&planned), [ask]);
        for trip in [Trip::Waits(question()?), Trip::Replan] {
            planned.trip = trip;
            assert_eq!(decide(&planned), []);
        }
        planned.trip = Trip::No;
        assert_eq!(decide(&planned), [Action::Activate("BAT-0001".parse()?)]);
        // One that was stopped waits for a plan, whatever the answer.
        let mut stopped = batch(1, BatchStatus::Failed, Vec::new())?;
        stopped.is_stopped = true;
        let mut stopped = view(vec![stopped])?;
        stopped.trip = Trip::Due(1, why());
        assert_eq!(decide(&stopped), []);
        // With no Batch left there is nothing to hold.
        let mut over = view(vec![batch(1, BatchStatus::Completed, Vec::new())?])?;
        over.trip = Trip::Due(1, why());
        assert_eq!(decide(&over), []);
        Ok(())
    }

    #[test]
    fn batch_decide_audits_once_all_landed_and_completes_on_a_pass() -> TestResult {
        let tasks = vec![
            task(1, TaskStatus::Completed)?,
            task(2, TaskStatus::Dropped)?,
            task(3, TaskStatus::Cancelled)?,
        ];
        let mut batch = batch(1, BatchStatus::Active, tasks)?;
        let now = |batch: &BatchView| -> Result<Vec<Action>, Box<dyn Error>> {
            Ok(decide(&view(vec![batch.clone()])?))
        };
        assert_eq!(now(&batch)?, [round(1)?]);
        batch.is_audit_held = true;
        assert_eq!(now(&batch)?, []);
        batch.is_audit_held = false;
        batch.audit = audited(1, true, false);
        assert_eq!(now(&batch)?, [Action::Complete(batch.key.clone())]);
        // Work that landed after an audit is audited, whatever that one said.
        for passed in [true, false] {
            batch.audit = audited(1, passed, true);
            assert_eq!(now(&batch)?, [round(2)?]);
        }
        Ok(())
    }

    #[test]
    fn fix_loop_decides_what_follows_an_audit_that_failed() -> TestResult {
        let mut batch = batch(
            1,
            BatchStatus::Active,
            vec![task(1, TaskStatus::Completed)?],
        )?;
        let key = batch.key.clone();
        batch.audit = audited(2, false, false);
        batch.has_findings = true;
        let why = || vec![Why::Audits(2, 0)];
        let about = About::Audit(key.clone(), 2, 1);
        for (why, answer, expected) in [
            (
                Vec::new(),
                Answer::None,
                Some(Action::Fix(key.clone(), 2, 1)),
            ),
            (why(), Answer::None, Some(Action::Ask(about, why()))),
            (why(), Answer::Waits(question()?), None),
            (
                why(),
                Answer::Given(Pick::Again),
                Some(Action::Fix(key.clone(), 2, 1)),
            ),
            (
                why(),
                Answer::Given(Pick::Followups),
                Some(Action::Defer(key.clone())),
            ),
        ] {
            batch.failure = Some(AuditFailure {
                round: 2,
                given_up: 1,
                why,
                answer,
            });
            let expected: Vec<Action> = expected.into_iter().collect();
            assert_eq!(decide(&view(vec![batch.clone()])?), expected);
        }
        // Each finding is put off.
        batch.has_findings = false;
        let complete = Action::Complete(key.clone());
        assert_eq!(decide(&view(vec![batch.clone()])?), [complete]);
        // The fix landed: its findings are fixed before the next audit.
        batch.failure = None;
        batch.audit = audited(2, false, true);
        batch.has_findings = true;
        assert_eq!(decide(&view(vec![batch.clone()])?), [Action::Fixed(key)]);
        batch.has_findings = false;
        assert_eq!(decide(&view(vec![batch])?), [round(3)?]);
        Ok(())
    }

    #[test]
    fn fix_limits_audit_no_batch_while_a_question_about_its_audit_waits() -> TestResult {
        let mut batch = batch(
            1,
            BatchStatus::Active,
            vec![task(1, TaskStatus::Completed)?],
        )?;
        batch.unreadable = Answer::Waits(question()?);
        assert_eq!(decide(&view(vec![batch.clone()])?), []);
        batch.unreadable = Answer::Given(Pick::Again);
        assert_eq!(decide(&view(vec![batch])?), [round(1)?]);
        Ok(())
    }

    #[test]
    fn batch_decide_audits_no_task_this_hub_did_not_land() -> TestResult {
        let elsewhere = TaskView {
            has_landed: false,
            ..task(2, TaskStatus::Completed)?
        };
        let told = Told::NotLanded("BAT-0001".parse()?, elsewhere.key.clone());
        assert_eq!(
            decided(vec![task(1, TaskStatus::Completed)?, elsewhere])?,
            [Action::Tell(told)]
        );
        Ok(())
    }

    #[test]
    fn batch_decide_completes_a_batch_without_work_unaudited() -> TestResult {
        let complete = [Action::Complete("BAT-0001".parse()?)];
        assert_eq!(decided(Vec::new())?, complete);
        assert_eq!(decided(vec![task(1, TaskStatus::Dropped)?])?, complete);
        Ok(())
    }

    #[test]
    fn batch_decide_starts_no_run_for_a_session_and_still_lands_and_closes() -> TestResult {
        let session = |batches| -> Result<Vec<Action>, Box<dyn Error>> {
            Ok(decide(&View {
                rules: rules_of(DispatchDriver::Session),
                ..view(batches)?
            }))
        };
        let at_work = vec![task(1, TaskStatus::Planned)?, proved_task(2)?];
        let active = batch(1, BatchStatus::Active, at_work)?;
        assert_eq!(session(vec![active])?, [land(2)?]);
        let landed = vec![task(1, TaskStatus::Completed)?];
        let mut landed = batch(1, BatchStatus::Active, landed)?;
        assert_eq!(session(vec![landed.clone()])?, []);
        landed.audit = audited(1, true, true);
        assert_eq!(session(vec![landed.clone()])?, []);
        landed.audit = audited(1, true, false);
        let complete = Action::Complete(landed.key.clone());
        assert_eq!(session(vec![landed])?, [complete]);
        let planned = batch(1, BatchStatus::Planned, vec![task(1, TaskStatus::Planned)?])?;
        let activate = Action::Activate(planned.key.clone());
        assert_eq!(session(vec![planned])?, [activate]);
        Ok(())
    }

    #[test]
    fn waits_names_what_each_task_of_the_batch_waits_for() -> TestResult {
        let run: RunKey = "RUN-00000001".parse()?;
        let planned = |number, guard, stopped| -> Result<TaskView, Box<dyn Error>> {
            Ok(TaskView {
                guard,
                stopped,
                ..task(number, TaskStatus::Planned)?
            })
        };
        let told = TaskView {
            told: vec!["land_dirty: ABC-0010 does not land".to_owned()],
            ..proved_task(10)?
        };
        let mut batch = batch(
            1,
            BatchStatus::Active,
            vec![
                planned(1, Guard::Open, Some(Stopped::Cancelled(run.clone())))?,
                planned(2, Guard::Open, Some(Stopped::NotStarted(run)))?,
                planned(3, Guard::Shut("ABC-0003 depends".to_owned()), None)?,
                planned(4, Guard::Exclusive, None)?,
                planned(5, Guard::Open, None)?,
                task(6, TaskStatus::Running)?,
                proved_task(7)?,
                task(8, TaskStatus::ReadyToIntegrate)?,
                task(9, TaskStatus::Failed)?,
                told,
                task(11, TaskStatus::Claimed)?,
                task(12, TaskStatus::Deferred)?,
                task(13, TaskStatus::Completed)?,
                task(14, TaskStatus::Dropped)?,
            ],
        )?;
        let waits = |batch: &BatchView, driver| super::waits(&Trip::No, batch, driver);
        let lines = waits(&batch, DispatchDriver::Hub);
        assert_eq!(
            lines,
            [
                "RUN-00000001 of ABC-0001 was cancelled; eawf run dispatch ABC-0001 starts another",
                "RUN-00000001 of ABC-0002 did not start",
                "ABC-0003 depends",
                "ABC-0004 starts once no other Task keeps it from running",
                "ABC-0005 starts next",
                "the Run of ABC-0006 is at work",
                "ABC-0007 is to land",
                "ABC-0008 has no commit that the hub proved with its gates, so it does not land",
                "ABC-0009 failed and is tried again",
                "land_dirty: ABC-0010 does not land",
                "the Run of ABC-0011 waits to start",
                "ABC-0012 is DEFERRED",
            ]
        );
        let session = waits(&batch, DispatchDriver::Session);
        assert_eq!(session[4], "ABC-0005 waits for your session to dispatch it");
        batch.tasks = vec![task(1, TaskStatus::Completed)?];
        assert_eq!(
            waits(&batch, DispatchDriver::Hub),
            ["the audit of BAT-0001"]
        );
        batch.told = vec!["BAT-0001 waits: round 1 of its audit failed".to_owned()];
        assert_eq!(waits(&batch, DispatchDriver::Hub), batch.told);
        batch.status = BatchStatus::Planned;
        assert_eq!(waits(&batch, DispatchDriver::Hub), ["BAT-0001 is PLANNED"]);
        Ok(())
    }

    #[test]
    fn fix_limits_name_the_open_question_in_what_a_batch_waits_for() -> TestResult {
        let asked = Answer::Waits(question()?);
        let lines = |trip: &Trip, batch: &BatchView| waits(trip, batch, DispatchDriver::Hub);
        let waits_for = |what: &str| {
            format!("{what} waits for your answer to ACT-0001; eawf question list shows it")
        };
        let failed = failed_task(1, vec![Why::Runs(3)], asked.clone())?;
        let mut batch = batch(1, BatchStatus::Active, vec![failed])?;
        assert_eq!(
            lines(&Trip::Waits(question()?), &batch),
            [
                waits_for("the next Batch"),
                waits_for("ABC-0001 is FAILED and")
            ]
        );
        let mut refused = task(1, TaskStatus::Planned)?;
        refused.refusal = asked.clone();
        batch.tasks = vec![refused];
        assert_eq!(
            lines(&Trip::No, &batch),
            [waits_for("ABC-0001 cannot start and")]
        );
        batch.tasks = vec![task(1, TaskStatus::Completed)?];
        batch.unreadable = asked.clone();
        assert_eq!(lines(&Trip::No, &batch), [waits_for("BAT-0001")]);
        batch.unreadable = Answer::None;
        batch.failure = Some(AuditFailure {
            round: 3,
            given_up: 0,
            why: vec![Why::Audits(3, 0)],
            answer: asked,
        });
        assert_eq!(lines(&Trip::No, &batch), [waits_for("BAT-0001")]);
        batch.is_stopping = true;
        assert_eq!(lines(&Trip::No, &batch), ["BAT-0001 stops, as you chose"]);
        batch.status = BatchStatus::Failed;
        assert!(lines(&Trip::No, &batch)[0].contains("apply a new plan"));
        batch.status = BatchStatus::Planned;
        let replan = lines(&Trip::Replan, &batch);
        assert_eq!(replan.len(), 2);
        assert!(replan[0].contains("apply a new plan"), "{replan:?}");
        Ok(())
    }

    /// An index the records of a test are applied to, with BAT-0001 of the
    /// Tasks ABC-0001 and ABC-0002, the second of which depends on the first.
    struct Log {
        index: Index,
        seq: u64,
        /// When the next record is written.
        at: &'static str,
    }

    impl Log {
        fn new() -> Result<Self, Box<dyn Error>> {
            let task = |key: &str, on: &[&str]| {
                json!({
                    "key": key, "title": "t", "kind": "feature", "origin": null, "intent": "i",
                    "criteria": [{"id": "c1", "text": "it works"}], "depends_on": on,
                    "write_claims": [format!("src/{key}")], "batch": "BAT-0001", "gates": [],
                    "status": "PLANNED",
                })
            };
            let mut log = Self {
                index: Index::default(),
                seq: 0,
                at: AT,
            };
            let batch = json!({
                "key": "BAT-0001", "milestone": "MLS-0001", "status": "ACTIVE", "title": "b",
            });
            log.plans(
                "PRV-0001",
                &[batch],
                &[task("ABC-0001", &[]), task("ABC-0002", &["ABC-0001"])],
            )?;
            Ok(log)
        }

        /// Applies the plan `plan` of MLS-0001, which adds `batches` with
        /// `tasks`.
        fn plans(&mut self, plan: &str, batches: &[Value], tasks: &[Value]) -> TestResult {
            self.apply(
                "plan.applied",
                json!({
                    "plan": plan,
                    "milestone": {
                        "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                        "status": "ACTIVE", "branch": "feature/abc", "base": SHA,
                    },
                    "batches": batches, "tasks": tasks, "cancelled": [],
                }),
            )
        }

        fn apply(&mut self, kind: &str, data: Value) -> TestResult {
            let body = match kind {
                "plan.applied" => Body::PlanApplied(serde_json::from_value(data)?),
                "entity.created" => Body::EntityCreated(serde_json::from_value(data)?),
                "task.status" => Body::TaskStatus(serde_json::from_value(data)?),
                "run.status" => Body::RunStatus(serde_json::from_value(data)?),
                "batch.step" => Body::BatchStep(serde_json::from_value(data)?),
                "run.launch" => Body::RunLaunch(serde_json::from_value(data)?),
                "notice" => Body::Notice(serde_json::from_value(data)?),
                "question.set" => Body::QuestionSet(serde_json::from_value(data)?),
                "entity.status" => Body::EntityStatus(serde_json::from_value(data)?),
                other => return Err(format!("no test writes {other}").into()),
            };
            self.index.apply(Record {
                seq: self.seq,
                prev: None,
                at: UtcMillis::try_from(self.at.to_owned())?,
                actor: "hub".to_owned(),
                repo: "ABC".parse()?,
                payload: Payload::Inline(body),
            });
            self.seq += 1;
            Ok(())
        }

        /// Makes a QUEUED Run `number` of ABC-0001.
        fn run(&mut self, number: u32) -> TestResult {
            self.apply(
                "entity.created",
                json!({
                    "request": {
                        "operation": DISPATCH, "idempotency_key": format!("run-{number}"),
                        "digest": format!("sha256:{}", "0".repeat(64)),
                    },
                    "entity": {"kind": "run", "row": {
                        "key": format!("RUN-{number:08}"), "task_key": "ABC-0001", "job_key": null,
                        "status": "QUEUED", "exit_class": null, "salvaged": false,
                        "retry_of": null, "interrupted_cause": null, "worktree_disposition": null,
                    }},
                }),
            )
        }

        /// Launches the Run `number` on the plan login of Claude.
        fn launch(&mut self, number: u32) -> TestResult {
            let digest = format!("sha256:{}", "0".repeat(64));
            self.apply(
                "run.launch",
                json!({
                    "run": format!("RUN-{number:08}"), "selector": "implement",
                    "provider": "claude", "driver": "sdk", "model": "m",
                    "effort_requested": "high", "max_turns": null, "fallback": null,
                    "auth": "subscription", "rules_digest": digest, "rules_bytes": 0,
                    "memory_ids": [], "memory_digest": digest, "memory_bytes": 0,
                    "policy_digest": digest,
                }),
            )
        }

        fn task_is(&mut self, status: &str) -> TestResult {
            self.apply("task.status", json!({"task": "ABC-0001", "status": status}))
        }

        fn run_is(&mut self, number: u32, status: &str) -> TestResult {
            let run = format!("RUN-{number:08}");
            self.apply("run.status", json!({"run": run, "status": status}))
        }

        /// Applies the step `name` of ABC-0001, or of the Batch for an audit.
        fn step(&mut self, name: &str, reference: Value) -> TestResult {
            let task = (name != "audited").then_some("ABC-0001");
            self.apply(
                "batch.step",
                json!({
                    "batch": "BAT-0001", "task": task, "run": "RUN-00000001", "step": name,
                    "ref": reference, "at": AT,
                }),
            )
        }

        fn landed(&mut self) -> TestResult {
            self.step("landed", json!({"sha": SHA, "source": SHA, "onto": SHA}))
        }

        fn audited(&mut self, verdict: &str, round: u32) -> TestResult {
            self.step(
                "audited",
                json!({
                    "audit_run": "RUN-00000009", "verdict": verdict, "round": round,
                    "commit": SHA, "failed": [],
                }),
            )
        }

        /// Files the notice of `cause` about ABC-0001 or BAT-0001.
        fn notice(&mut self, cause: Cause, about: &str, text: &str) -> TestResult {
            let project = "ABC".parse()?;
            let subject = if about.starts_with("BAT") {
                batch_urn(&project, &about.parse()?).ok_or("no URN")?
            } else {
                task_urn(&project, &about.parse()?)?
            };
            self.apply(
                "notice",
                json!({
                    "key": notice::key(cause, Some(&subject)), "code": cause.as_str(),
                    "text": text, "subject": subject, "cleared": false,
                }),
            )
        }

        fn runs(&self) -> Result<RunsLoaded, Box<dyn Error>> {
            Ok(self.index.runs_loaded().ok_or("no stream is deferred")?)
        }

        fn batch(&self) -> Result<BatchView, Box<dyn Error>> {
            let project = "ABC".parse()?;
            let rules = rules_of(DispatchDriver::Hub);
            let mut all = views(&self.index, self.runs()?, &project, rules);
            let mut view = all.pop().ok_or("no Milestone is ACTIVE")?;
            assert!(all.is_empty());
            assert_eq!(view.branch.as_deref(), Some("feature/abc"));
            Ok(view.batches.pop().ok_or("no Batch")?)
        }

        fn task(&self) -> Result<TaskView, Box<dyn Error>> {
            Ok(self.batch()?.tasks.remove(0))
        }
    }

    #[test]
    fn a_view_holds_the_guards_of_each_planned_task() -> TestResult {
        let batch = Log::new()?.batch()?;
        assert_eq!(batch.status, BatchStatus::Active);
        assert_eq!(batch.tasks[0].guard, Guard::Open);
        let Guard::Shut(why) = &batch.tasks[1].guard else {
            return Err(format!("{:?}", batch.tasks[1]).into());
        };
        assert!(why.contains("ABC-0001 is PLANNED"), "{why}");
        Ok(())
    }

    #[test]
    fn a_view_shows_the_hidden_characters_of_a_claim_that_shuts_a_guard() -> TestResult {
        let mut log = Log::new()?;
        let task = |number: u32, status: &str| {
            json!({
                "key": format!("ABC-{number:04}"), "title": "t", "kind": "feature",
                "origin": null, "intent": "i", "criteria": [{"id": "c1", "text": "it works"}],
                "depends_on": [], "write_claims": ["src/x\u{202e}y"], "batch": "BAT-0001",
                "gates": [], "status": status,
            })
        };
        log.apply(
            "plan.applied",
            json!({
                "plan": "PRV-0002",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": "feature/abc", "base": SHA,
                },
                "batches": [], "tasks": [task(3, "RUNNING"), task(4, "PLANNED")],
                "cancelled": [],
            }),
        )?;
        let batch = log.batch()?;
        let guard = batch
            .tasks
            .iter()
            .find(|task| task.key.as_str() == "ABC-0004");
        let Some(Guard::Shut(why)) = guard.map(|task| &task.guard) else {
            return Err(format!("{batch:?}").into());
        };
        assert!(why.contains("src/x\\u{202e}y"), "{why}");
        Ok(())
    }

    #[test]
    fn a_view_tells_a_cancelled_run_from_one_that_did_not_start() -> TestResult {
        let mut log = Log::new()?;
        assert_eq!(log.task()?.stopped, None);
        log.run(1)?;
        log.task_is("CLAIMED")?;
        assert_eq!(log.task()?.stopped, None);
        log.run_is(1, "FAILED")?;
        log.task_is("PLANNED")?;
        let run: RunKey = "RUN-00000001".parse()?;
        assert_eq!(log.task()?.stopped, Some(Stopped::NotStarted(run)));
        // The operator dispatched it again and cancelled that Run.
        log.run(2)?;
        log.task_is("CLAIMED")?;
        log.run_is(2, "CANCELLED")?;
        log.task_is("PLANNED")?;
        let run: RunKey = "RUN-00000002".parse()?;
        assert_eq!(log.task()?.stopped, Some(Stopped::Cancelled(run)));
        // A retry of work that failed is a dispatch like the first.
        log.run(3)?;
        for status in ["CLAIMED", "RUNNING", "FAILED", "PLANNED"] {
            log.task_is(status)?;
        }
        log.run_is(3, "FAILED")?;
        assert_eq!(log.task()?.stopped, None);
        Ok(())
    }

    #[test]
    fn a_view_takes_only_a_passed_commit_as_proved() -> TestResult {
        let mut log = Log::new()?;
        for (commit, passed, is_proved) in [
            (Value::Null, true, false),
            (json!(SHA), false, false),
            (json!(SHA), true, true),
        ] {
            log.step(
                "gated",
                json!({"commit": commit, "passed": passed, "failed": []}),
            )?;
            let task = log.task()?;
            assert_eq!((task.is_proved, task.has_landed), (is_proved, false));
        }
        log.landed()?;
        let task = log.task()?;
        assert!(task.is_proved && task.has_landed);
        Ok(())
    }

    /// The Runs of a stopped Batch end before it is FAILED, and a plan can
    /// come meanwhile.
    #[test]
    fn fix_limits_go_on_after_a_plan_that_came_before_the_batch_was_failed() -> TestResult {
        const LATER: &str = "2027-01-14T10:00:00.000Z";
        for (planned_at, holds) in [(AT, true), (LATER, false)] {
            let request = |operation: &str, key: &str| {
                let digest = format!("sha256:{}", "0".repeat(64));
                json!({"operation": operation, "idempotency_key": key, "digest": digest})
            };
            let subject = task_urn(&"ABC".parse()?, &"ABC-0001".parse()?)?;
            let mut log = Log::new()?;
            log.run(1)?;
            log.task_is("FAILED")?;
            // The set is written once to ask and once with the answer.
            for (operation, key) in [
                ("batch.fix.ask", "fix-loop:task:ABC-0001:RUN-00000001"),
                ("question.answer", "told-1"),
            ] {
                log.apply(
                    "question.set",
                    json!({
                        "request": request(operation, key),
                        "set": {
                            "key": "QSET-0001", "revision": 2, "title": "t", "scope_ref": subject,
                            "asked_by": {"principal": "hub", "run": null}, "questions": ["ACT-0001"],
                            "bulk": {"all_recommended": false},
                        },
                        "questions": [{
                            "key": "ACT-0001", "revision": 2, "kind": "fork", "gate": "fork",
                            "protected": true, "subject_ref": subject, "bound_digest": null,
                            "header": "h", "question": "q",
                            "explanation": {"summary": "s", "body": null, "terms": []},
                            "select": "single", "min_select": null, "max_select": null, "options": [],
                            "allow_custom": false, "allow_note": true, "depends_on": [],
                            "bulk_eligible": false, "display": [], "on_seal": {"variant": "None"},
                            "status": "SEALED",
                            "resolution": {
                                "by": "operator", "principal": "OP-0007", "policy": null,
                                "option_ids": ["stop"], "added_options": [], "note": null,
                                "via": "direct", "channel": "cli",
                                "shown": {"explanation": "none", "display": "none"},
                                "decision_digest": format!("sha256:{}", "0".repeat(64)), "at": "2027-01-14T09:12:40Z",
                            },
                        }],
                    }),
                )?;
            }
            assert!(log.batch()?.is_stopping);
            log.at = planned_at;
            log.plans("PRV-0002", &[], &[])?;
            log.apply(
                "entity.status",
                json!({
                    "request": request(OPERATION, "failed"),
                    "entity": {"kind": "batch", "move": {
                        "key": "BAT-0001", "from": "ACTIVE", "to": "FAILED",
                    }},
                }),
            )?;
            assert_eq!(log.batch()?.is_stopped, holds, "{planned_at}");
        }
        Ok(())
    }

    #[test]
    fn a_view_marks_an_audit_stale_once_work_lands_after_it() -> TestResult {
        let mut log = Log::new()?;
        assert_eq!(log.batch()?.audit, None);
        log.landed()?;
        log.audited("pass-with-followups", 1)?;
        assert_eq!(log.batch()?.audit, audited(1, true, false));
        log.landed()?;
        assert_eq!(log.batch()?.audit, audited(1, true, true));
        log.audited("fail", 2)?;
        assert_eq!(log.batch()?.audit, audited(2, false, false));
        Ok(())
    }

    #[test]
    fn a_view_reads_the_notices_that_hold_a_landing_or_an_audit() -> TestResult {
        let mut log = Log::new()?;
        log.notice(Cause::LandingWaits, "ABC-0001", "it waits")?;
        assert_eq!(log.task()?.told, ["it waits"]);
        log.notice(Cause::LandingConflict, "ABC-0001", "it conflicts")?;
        assert_eq!(log.task()?.told, ["it waits", "it conflicts"]);
        log.notice(Cause::AuditWaits, "BAT-0001", "no verdict")?;
        assert!(!log.batch()?.is_audit_held);
        log.notice(Cause::AuditHeld, "BAT-0001", "none to come")?;
        let batch = log.batch()?;
        assert!(batch.is_audit_held);
        assert_eq!(batch.told, ["no verdict", "none to come"]);
        Ok(())
    }

    #[test]
    fn a_task_keeps_the_first_start_its_steps_name() -> TestResult {
        let mut log = Log::new()?;
        let started = |log: &Log| -> Result<Option<String>, Box<dyn Error>> {
            let start = log.index.task_start("BAT-0001", "ABC-0001", log.runs()?);
            Ok(start.map(|start| start.as_str().to_owned()))
        };
        for (head, expected) in [
            (Value::Null, None),
            (json!(SHA), Some(SHA)),
            (json!(OTHER_SHA), Some(SHA)),
        ] {
            log.step("dispatched", json!({"provider_session": "s", "head": head}))?;
            assert_eq!(started(&log)?.as_deref(), expected);
        }
        Ok(())
    }

    #[test]
    fn progress_names_the_batch_its_tasks_and_what_it_waits_for() -> TestResult {
        let log = Log::new()?;
        let project = "ABC".parse()?;
        let progress = progress(&log.index, log.runs()?, &project, DispatchDriver::Session)
            .ok_or("no Batch")?;
        assert_eq!(progress.key.as_str(), "BAT-0001");
        assert_eq!(progress.status, BatchStatus::Active);
        let tasks: Vec<(&str, TaskStatus)> = progress
            .tasks
            .iter()
            .map(|task| (task.key.as_str(), task.status))
            .collect();
        let planned = TaskStatus::Planned;
        assert_eq!(tasks, [("ABC-0001", planned), ("ABC-0002", planned)]);
        assert_eq!(progress.waits_for.len(), 2);
        assert_eq!(
            progress.waits_for[0],
            "ABC-0001 waits for your session to dispatch it"
        );
        Ok(())
    }

    #[test]
    fn batch_decide_lets_others_pass_an_exclusive_task_whose_dispatch_was_refused() -> TestResult {
        let refused = |guard| -> Result<TaskView, Box<dyn Error>> {
            Ok(TaskView {
                exclusive: true,
                is_refused: true,
                guard,
                ..task(1, TaskStatus::Planned)?
            })
        };
        let plain = task(2, TaskStatus::Planned)?;
        assert_eq!(
            decided(vec![refused(Guard::Open)?, plain.clone()])?,
            [start(1)?, start(2)?]
        );
        // Another one runs, and it may be refused once that is over.
        assert_eq!(
            decided(vec![refused(Guard::Exclusive)?, plain])?,
            [start(2)?]
        );
        // It is not the first that keeps another exclusive one waiting.
        let next = TaskView {
            exclusive: true,
            ..task(3, TaskStatus::Planned)?
        };
        assert_eq!(
            decided(vec![refused(Guard::Open)?, next])?,
            [start(1)?, start(3)?]
        );
        Ok(())
    }

    /// Two Tasks to dispatch, one to land and two Batches to audit.
    fn wanted() -> Result<Wanted, Box<dyn Error>> {
        let on = || "feature/abc".to_owned();
        Ok(Wanted {
            dispatches: vec![(on(), "ABC-0001".parse()?), (on(), "ABC-0002".parse()?)],
            stops: Vec::new(),
            merges: Vec::new(),
            landings: vec![(on(), "BAT-0001".parse()?, "ABC-0003".parse()?)],
            audits: vec![
                (on(), "BAT-0002".parse()?, NonZeroU32::MIN),
                (on(), "BAT-0003".parse()?, NonZeroU32::MIN),
            ],
        })
    }

    /// The numbers of the Tasks that `under` starts of [`wanted`], and its job
    /// for the main checkout.
    fn starts(under: &Under) -> Result<(Vec<String>, String), Box<dyn Error>> {
        let (dispatches, checkout) = under.starts(wanted()?);
        let tasks = dispatches.into_iter().map(|(_, task)| task.to_string());
        let job = match checkout {
            None => "none".to_owned(),
            Some(ForCheckout::Land(_, _, all)) => format!("land {}", all.len()),
            Some(ForCheckout::Audit((_, batch, _))) => format!("audit {batch}"),
        };
        Ok((tasks.collect(), job))
    }

    fn both() -> Vec<String> {
        vec!["ABC-0001".to_owned(), "ABC-0002".to_owned()]
    }

    #[test]
    fn what_was_refused_waits_for_its_time_and_keeps_nothing_else() -> TestResult {
        let later = Instant::now() + RETRY;
        let mut under = Under::default();
        assert_eq!(starts(&under)?, (both(), "land 1".to_owned()));
        under.land_at = Some(later);
        assert_eq!(starts(&under)?, (both(), "audit BAT-0002".to_owned()));
        under.audit_at.insert("BAT-0002".parse()?, later);
        assert_eq!(starts(&under)?, (both(), "audit BAT-0003".to_owned()));
        under.audit_at.insert("BAT-0003".parse()?, later);
        assert_eq!(starts(&under)?, (both(), "none".to_owned()));
        under.dispatch_at.insert("ABC-0001".parse()?, later);
        let second = vec!["ABC-0002".to_owned()];
        assert_eq!(starts(&under)?, (second, "none".to_owned()));
        // Its time has come, and is no longer one to wake for.
        under
            .dispatch_at
            .insert("ABC-0001".parse()?, Instant::now());
        assert_eq!(starts(&under)?, (both(), "none".to_owned()));
        assert_eq!(under.next(), Some(later));
        let under = Under {
            step_at: Some(later),
            ..Under::default()
        };
        assert_eq!(starts(&under)?, (Vec::new(), "none".to_owned()));
        assert_eq!(under.next(), Some(later));
        Ok(())
    }

    #[tokio::test]
    async fn a_job_that_ended_leaves_its_place_and_says_what_waits() -> TestResult {
        let id = tokio::spawn(async {}).id();
        let other = tokio::spawn(async {}).id();
        let checkout = |job| {
            Some(Checkout {
                job,
                audits: None,
                told_at: Instant::now(),
            })
        };
        let mut under = Under {
            dispatching: Some(id),
            checkout: checkout(other),
            ..Under::default()
        };
        assert_eq!(starts(&under)?, (Vec::new(), "none".to_owned()));
        under.ended(Ok((id, Done::Dispatched(vec!["ABC-0001".parse()?]))));
        let second = vec!["ABC-0002".to_owned()];
        assert_eq!(starts(&under)?, (second.clone(), "none".to_owned()));
        under.ended(Ok((other, Done::Landed(true))));
        assert_eq!(starts(&under)?, (second, "audit BAT-0002".to_owned()));
        // A record wakes a landing that waits, also one that came while it
        // was under way.
        under.woken();
        assert_eq!(under.land_at, None);
        under.ended(Ok((other, Done::Landed(true))));
        assert_eq!(under.land_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_step_that_failed_on_a_defect_hurries_nothing() -> TestResult {
        let mut jobs: JoinSet<Done> = JoinSet::new();
        jobs.spawn(std::future::pending()).abort();
        let ended = jobs.join_next_with_id().await.ok_or("no job")?;
        let mut under = Under::default();
        under.ended(ended);
        assert_eq!(starts(&under)?, (Vec::new(), "none".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn an_audit_without_a_result_of_its_gates_waits_longer_each_time() -> TestResult {
        tokio::time::pause();
        let id = tokio::spawn(async {}).id();
        let batch: BatchKey = "BAT-0002".parse()?;
        let mut under = Under::default();
        let mut waits = || {
            under.ended(Ok((id, Done::Audited(batch.clone(), Again::Slower))));
            let at = under.audit_at.get(&batch);
            at.map(|at| at.duration_since(Instant::now()).as_secs())
        };
        let all: Vec<_> = (0..7).filter_map(|_| waits()).collect();
        assert_eq!(all, [30, 60, 120, 240, 480, 600, 600]);
        under.ended(Ok((id, Done::Audited(batch.clone(), Again::No))));
        assert!(under.gate_tries.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_audit_waits_for_a_login_that_was_not_refused() -> TestResult {
        tokio::time::pause();
        let written = |secs| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
        let claude = |secs| (Provider::Claude, LoginAuth::Subscription, written(secs));
        let codex = (Provider::Codex, LoginAuth::ApiKey, None);
        let (now, at) = (Instant::now(), Instant::now() + RETRY_MAX);
        let wait = |before: &[_], refused: &[_]| LoginWait {
            before: before.to_vec(),
            refused: refused.to_vec(),
            at,
            told: (Cause::LoginMissing, String::new()),
        };
        // None there: only a sign-in helps.
        let none = wait(&[], &[]);
        assert!(!none.is_over(&Vec::new(), at));
        assert!(none.is_over(&vec![claude(1)], now));
        // One was refused: the same one does not help later either.
        let refused = wait(&[claude(1)], &[claude(1)]);
        assert!(!refused.is_over(&vec![claude(1)], at));
        assert!(refused.is_over(&vec![claude(2)], now));
        assert!(refused.is_over(&vec![claude(1), codex], now));
        // One was limited: it is tried again later.
        let limited = wait(&[codex], &[]);
        assert!(!limited.is_over(&vec![codex], now));
        assert!(!limited.is_over(&Vec::new(), at));
        assert!(limited.is_over(&vec![codex], at));

        let id = tokio::spawn(async {}).id();
        let batch: BatchKey = "BAT-0002".parse()?;
        let mut under = Under {
            land_at: Some(at),
            ..Under::default()
        };
        under.ended(Ok((id, Done::Audited(batch.clone(), Again::Login(none)))));
        let active = BTreeSet::from([&batch]);
        assert_eq!(starts(&under)?.1, "audit BAT-0003");
        under.signed_in(&Vec::new(), &[], &active);
        assert_eq!(under.next(), Some(now + RETRY));
        assert_eq!(starts(&under)?.1, "audit BAT-0003");
        under.signed_in(&vec![claude(1)], &[], &active);
        assert_eq!(under.login_at, None);
        assert_eq!(starts(&under)?.1, "audit BAT-0002");
        // A Run completed on one of them, which was refused or was not.
        for (login, is_over) in [(codex, false), (claude(1), true)] {
            under.login_waits.insert(batch.clone(), refused.clone());
            under.signed_in(&vec![claude(1)], &[(login.0, login.1)], &active);
            assert_eq!(under.login_waits.is_empty(), is_over);
        }
        // One that is no longer at work waits for nothing.
        under
            .login_waits
            .insert("BAT-0009".parse()?, wait(&[], &[]));
        under.signed_in(&Vec::new(), &[], &active);
        assert!(under.login_waits.is_empty());
        Ok(())
    }

    #[test]
    fn the_time_of_a_notice_wakes_the_loop_once() {
        let job = |told_at| Under {
            checkout: Some(Checkout {
                job: tokio::runtime::Handle::current().spawn(async {}).id(),
                audits: None,
                told_at,
            }),
            ..Under::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        assert!(runtime.is_ok_and(|runtime| {
            let _inside = runtime.enter();
            let later = Instant::now() + RETRY;
            job(later).next() == Some(later) && job(Instant::now()).next().is_none()
        }));
    }

    #[test]
    fn a_milestone_that_is_not_active_has_no_view() -> TestResult {
        let mut log = Log::new()?;
        log.apply(
            "plan.applied",
            json!({
                "plan": "PRV-0002",
                "milestone": {
                    "key": "MLS-0002", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "PLANNED", "branch": "feature/def", "base": SHA,
                },
                "batches": [{
                    "key": "BAT-0002", "milestone": "MLS-0002", "status": "PLANNED", "title": "b",
                }],
                "tasks": [], "cancelled": [],
            }),
        )?;
        let all = views(
            &log.index,
            log.runs()?,
            &"ABC".parse()?,
            rules_of(DispatchDriver::Hub),
        );
        let keys: Vec<&str> = all.iter().map(|view| view.milestone.as_str()).collect();
        assert_eq!(keys, ["MLS-0001"]);
        Ok(())
    }

    #[test]
    fn a_task_the_operator_put_back_is_dispatched_like_a_new_one() -> TestResult {
        let mut log = Log::new()?;
        log.run(1)?;
        log.task_is("CLAIMED")?;
        log.run_is(1, "FAILED")?;
        log.apply(
            "task.status",
            json!({
                "task": "ABC-0001", "status": "PLANNED",
                "request": {
                    "operation": "domain.transition.apply", "idempotency_key": "back",
                    "digest": format!("sha256:{}", "0".repeat(64)),
                },
            }),
        )?;
        assert_eq!(log.task()?.stopped, None);
        Ok(())
    }

    #[test]
    fn a_run_from_before_the_task_had_a_batch_stops_nothing() -> TestResult {
        let mut log = Log {
            index: Index::default(),
            seq: 0,
            at: AT,
        };
        log.run(1)?;
        log.run_is(1, "CANCELLED")?;
        let planned = Log::new()?;
        let EntityRow::Task(row) = planned
            .index
            .row(EntityKind::Task, "ABC-0001")
            .ok_or("no row")?
        else {
            return Err("no Task".into());
        };
        log.apply(
            "plan.applied",
            json!({
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": "feature/abc", "base": SHA,
                },
                "batches": [{
                    "key": "BAT-0001", "milestone": "MLS-0001", "status": "ACTIVE", "title": "b",
                }],
                "tasks": [row], "cancelled": [],
            }),
        )?;
        assert_eq!(log.task()?.stopped, None);
        Ok(())
    }

    #[test]
    fn an_index_knows_the_runs_whose_login_was_refused() -> TestResult {
        let mut log = Log::new()?;
        for (number, class, is_refused) in [
            (1, "login_expired", true),
            (2, "auth_mismatch", true),
            (3, "crash", false),
        ] {
            log.run(number)?;
            let run = format!("RUN-{number:08}");
            log.apply(
                "run.status",
                json!({"run": run, "status": "FAILED", "exit_class": class}),
            )?;
            let refused = log.index.login_refused(log.runs()?);
            assert_eq!(refused.contains(&run), is_refused);
        }
        Ok(())
    }

    #[test]
    fn a_login_is_proved_by_a_run_launched_after_its_refusal_that_completed() -> TestResult {
        let mut log = Log::new()?;
        let launch = |log: &mut Log, number: u32| {
            log.run(number)?;
            log.launch(number)
        };
        let proved = |log: &Log| -> Result<bool, Box<dyn Error>> {
            let login = (record::Provider::Claude, LoginAuth::Subscription);
            Ok(log.index.login_proved(log.runs()?).contains(&login))
        };
        launch(&mut log, 1)?;
        launch(&mut log, 2)?;
        let refused = json!({
            "run": "RUN-00000001", "status": "FAILED", "exit_class": "login_expired",
        });
        log.apply("run.status", refused)?;
        // It was at work already when the other one was refused.
        log.run_is(2, "COMPLETED")?;
        assert!(!proved(&log)?);
        launch(&mut log, 3)?;
        log.run_is(3, "RUNNING")?;
        assert!(!proved(&log)?);
        log.run_is(3, "FAILED")?;
        assert!(!proved(&log)?);
        launch(&mut log, 4)?;
        log.run_is(4, "COMPLETED")?;
        assert!(proved(&log)?);

        launch(&mut log, 5)?;
        let refused = json!({
            "run": "RUN-00000005", "status": "FAILED", "exit_class": "auth_mismatch",
        });
        log.apply("run.status", refused)?;
        assert!(!proved(&log)?);
        Ok(())
    }

    /// What needs a repository with a hub, whose fixture is Linux only.
    #[cfg(target_os = "linux")]
    mod on_a_hub {
        use super::*;
        use crate::scheduler::login;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, scenario};

        async fn opened() -> Result<(Fixture, Arc<RepoState>), Box<dyn Error>> {
            let fixture = Fixture::new(scenario("work")?, SUBSCRIPTION).await?;
            let state = repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            Ok((fixture, state))
        }

        #[tokio::test]
        async fn a_step_that_no_longer_holds_is_not_written() -> TestResult {
            let (_fixture, state) = opened().await?;
            let plan = json!({
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": "feature/abc", "base": SHA,
                },
                "batches": [{
                    "key": "BAT-0001", "milestone": "MLS-0001", "status": "PLANNED", "title": "b",
                }],
                "tasks": [{
                    "key": "ABC-0002", "title": "t", "kind": "feature", "origin": null,
                    "intent": "i", "criteria": [{"id": "c1", "text": "it works"}],
                    "depends_on": [], "write_claims": ["src/a"], "batch": "BAT-0001", "gates": [],
                    "status": "PLANNED",
                }],
                "cancelled": [],
            });
            let (actor, body) = (
                HUB_ACTOR.to_owned(),
                Body::PlanApplied(serde_json::from_value(plan)?),
            );
            state.submit(NewRecord { actor, body })?.await?;
            let runs = state.load_runs().await?;
            let rules = rules_of(DispatchDriver::Hub);
            let now = || state.read(|index| views(index, runs, state.project(), rules));
            let revision =
                || state.read(|index| index.revision(EntityKind::Batch, "BAT-0001", runs));
            let stale = now().pop().ok_or("no view")?;
            let batch: BatchKey = "BAT-0001".parse()?;
            let activate = Action::Activate(batch.clone());

            step(&state, &stale, &Action::Complete(batch.clone()), &batch).await?;
            let before = revision();
            assert_eq!(now().pop().as_ref(), Some(&stale));
            step(&state, &stale, &activate, &batch).await?;
            let after = revision();
            assert_ne!(after, before);
            step(&state, &stale, &activate, &batch).await?;
            assert_eq!(revision(), after);
            Ok(())
        }

        #[tokio::test]
        async fn a_login_on_hold_could_take_no_auditor() -> TestResult {
            let (fixture, state) = opened().await?;
            let hub = &fixture.hub;
            let (provider, auth) = (Provider::Claude, LoginAuth::Subscription);
            let free = sign_ins(hub, &state).await;
            assert!(
                matches!(
                    free[..],
                    [(Provider::Claude, LoginAuth::Subscription, Some(_))]
                ),
                "{free:?}"
            );

            let reset = SystemTime::now() + RETRY;
            let limited = json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "resetsAt": reset.duration_since(SystemTime::UNIX_EPOCH)?.as_secs(),
                },
            });
            login::observe(&hub.scheduler.logins, &state, provider, auth, &limited).await;

            assert!(sign_ins(hub, &state).await.is_empty());
            Ok(())
        }

        #[tokio::test]
        async fn gates_without_a_result_run_again_unless_they_were_cancelled() -> TestResult {
            let (_fixture, state) = opened().await?;
            let runs = state.load_runs().await?;
            let task: TaskKey = "ABC-0001".parse()?;
            let gates = |error| AuditError::Gates {
                task: task.clone(),
                error,
            };
            let failed = gates(GateError::Differs("src/a".to_owned()));
            assert_eq!(again(&state, runs, &failed, false), Again::Slower);
            // No auditor started, before its Run was made or after.
            let refused = AuditError::NotStarted("no route".to_owned());
            assert_eq!(again(&state, runs, &refused, false), Again::Later);
            assert_eq!(again(&state, runs, &refused, true), Again::Slower);
            let request = RequestStamp::new(OPERATION, "cancel", &json!({}))?;
            let cancelled = gates(GateError::Cancelled { request });
            assert_eq!(again(&state, runs, &cancelled, true), Again::No);
            Ok(())
        }

        #[tokio::test]
        async fn a_loop_that_failed_on_a_defect_can_start_again() -> TestResult {
            let (fixture, state) = opened().await?;
            let loops = &fixture.hub.workers.loops;
            let project = state.project().clone();
            loops.lock().insert(project.clone(), false);
            watched(Arc::clone(&fixture.hub), state).abort();
            let is_forgotten = async {
                while loops.lock().contains_key(&project) {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(RETRY, is_forgotten).await?;
            Ok(())
        }

        /// The repository of `fixture` with what `log` holds, which takes no
        /// record.
        fn unwritable(fixture: &Fixture, log: Log) -> Result<Arc<RepoState>, Box<dyn Error>> {
            let repo = eawf_layout::Repo {
                main_root: fixture.main.clone(),
                class: eawf_layout::Class::Managed,
            };
            let state = RepoState::read_only("ABC".parse()?, repo, log.index);
            Ok(Arc::new(state))
        }

        #[tokio::test]
        async fn a_step_the_store_refuses_waits_for_its_next_try() -> TestResult {
            let (fixture, _state) = opened().await?;
            let mut log = Log::new()?;
            for task in ["ABC-0001", "ABC-0002"] {
                log.apply("task.status", json!({"task": task, "status": "DROPPED"}))?;
            }
            let state = unwritable(&fixture, log)?;
            let (mut under, mut jobs) = (Under::default(), JoinSet::new());
            let refused = "ABC-0001".parse()?;
            under.dispatch_at.insert(refused, Instant::now() + RETRY);

            assert!(pass(&fixture.hub, &state, false, &mut under, &mut jobs).await);

            assert!(under.step_at.is_some_and(|at| at > Instant::now()));
            assert!(under.dispatch_at.is_empty(), "the Task was dropped");
            Ok(())
        }

        #[tokio::test]
        async fn landing_waits_after_a_conflict_whose_failure_the_store_refuses() -> TestResult {
            let (fixture, _state) = opened().await?;
            let main = &fixture.main;
            let git = |args: &[&str]| -> Result<String, Box<dyn Error>> {
                let output = eawf_layout::process::command("git")
                    .arg("-C")
                    .arg(main)
                    .args(args)
                    .output()?;
                if !output.status.success() {
                    return Err(failed(args, &output).to_string().into());
                }
                Ok(String::from_utf8(output.stdout)?.trim().to_owned())
            };
            let branch = git(&["branch", "--show-current"])?;
            let commit = |text: &str| {
                std::fs::write(main.join("file"), text)?;
                git(&["add", "file"])?;
                git(&["commit", "--quiet", "-m", text])
            };
            git(&["checkout", "--quiet", "-b", "work"])?;
            commit("the worker's")?;
            let work = git(&["rev-parse", "HEAD"])?;
            git(&["checkout", "--quiet", &branch])?;
            commit("the owner's")?;
            let mut log = Log::new()?;
            log.run(1)?;
            log.step("gated", json!({"commit": work, "passed": true}))?;
            log.task_is("READY_TO_INTEGRATE")?;
            let state = unwritable(&fixture, log)?;
            let runs = state.load_runs().await?;
            let landing = (branch, "BAT-0001".parse()?, "ABC-0001".parse()?);

            let head = git(&["rev-parse", "HEAD"])?;
            let landed = land_one(&state, runs, &landing.0, &landing.1, &landing.2).await;
            assert!(matches!(landed, Err(NotLanded::Store(_))), "{landed:?}");
            assert!(land_all(state, runs, vec![landing]).await);
            assert_eq!(git(&["rev-parse", "HEAD"])?, head);
            Ok(())
        }
    }

    #[test]
    fn a_loop_ends_only_for_a_repository_that_is_not_its_hubs() {
        let refused = |code| {
            Refusal::Domain(DomainError {
                code,
                message: String::new(),
                entity_ref: None,
                guard: None,
                remediation: String::new(),
            })
        };
        assert!(is_gone(&refused(ErrorCode::RepoNotRegistered)));
        assert!(is_gone(&refused(ErrorCode::RepoOwnedByInstance)));
        assert!(!is_gone(&refused(ErrorCode::TransitionGuardFailed)));
    }

    #[test]
    fn shown_keeps_quoted_text_on_one_short_line_without_control_characters() {
        assert_eq!(shown(" a\nb\tc \n"), "a b c");
        assert_eq!(shown("a\u{1b}[31mb\u{202e}"), "a\\u{1b}[31mb\\u{202e}");
        let long = shown(&"x".repeat(3 * QUOTED_MAX));
        assert!(long.ends_with("x [cut]"));
        assert!(long.len() < QUOTED_MAX + 16);
    }

    #[test]
    fn each_refused_landing_has_a_remedy_that_names_the_branch_where_it_counts() {
        let elsewhere = NotLanded::Elsewhere {
            start: SHA.to_owned(),
            branch: "feature/abc".to_owned(),
        };
        assert_eq!(
            elsewhere.remedy("feature/abc"),
            "bring that commit onto feature/abc"
        );
        let internal = NotLanded::Internal("it stopped".to_owned());
        assert_eq!(
            internal.remedy("feature/abc"),
            "run eawf doctor if this stays"
        );
    }
}
