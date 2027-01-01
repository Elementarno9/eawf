//! Recovery after an unplanned restart, run at boot before admission.
//!
//! Every hub start goes over each registered repository's Runs before it
//! serves a request, so before the scheduler admits a new Run: a Run the
//! last hub left RUNNING is marked INTERRUPTED with cause `hub_restart`;
//! each interrupted Run gets its worktree disposition; a Run with a
//! provider session resumes under its own key, and every other one fails
//! `hub_restart` and its Task is dispatched once more; a Task Run left
//! QUEUED goes back to admission under its own key, unless its Task no longer
//! waits for it; a Task whose last Run
//! failed on infrastructure and never got its retry gets it; each Batch loop
//! continues after its last journalled step; of two Runs an earlier build
//! let one Task have at once, one goes on; a reviewer Run is never taken up
//! again, as the Run it works for asks anew; and one notice tells the
//! operator what a hub stop without a drain cost. A Run no route takes now
//! stays QUEUED with a notice that says what to do. The login pauses of the
//! last hub hold again before any of these Runs is admitted. A drain leaves
//! its Runs INTERRUPTED with cause `drain` and a checkpoint, so they resume
//! and no notice is filed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_git::worktree::{TaskWorktree, WorktreeError};
use eawf_git::{GitError, Hold};
use eawf_layout::RuntimeKind;
use eawf_model::error::DomainError;
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::run::{ExitPolicy, RunBinding, RunExitClass, RunRecord, WorktreeDisposition};
use eawf_model::status::{EntityRef, EntityStatus, RunStatus, TaskStatus};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use tokio::task::{JoinHandle, JoinSet};

use eawf_store::record::{
    BatchStep, BatchStepDone, Body, EntityRow, ErrorSide, LoginPaused, ObjectId, Payload, RunError,
    RunStatusCause, RunStatusSet, UtcMillis,
};

use crate::index::{CurrentStatus, Index, RunsLoaded, is_terminal};
use crate::jail::review;
use crate::journal::{self, Continuation};
use crate::notice::{self, Cause};
use crate::ops::dispatch::NoStart;
use crate::ops::effect;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::scheduler::login::{self, Recorded};
use crate::scheduler::queue;
use crate::server::Hub;
use crate::worker::exit;
use crate::worker::supervise::{Left, MEMORY_MAX_BYTES, Retry, Start};
use crate::worker::task_status::{self, RunMove};

/// The actor of every record recovery writes.
const HUB_ACTOR: &str = "hub";

/// The steer line a Run that resumes after a hub restart starts with.
pub const RESUME_STEER: &str = "the hub restarted; continue where you stopped";

/// What recovery did in one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovered {
    /// The Runs found RUNNING and marked INTERRUPTED with `hub_restart`.
    pub marked: Vec<RunKey>,
    /// The interrupted Runs handed back to admission under their own key.
    pub resumed: Vec<RunKey>,
    /// The Task Runs found QUEUED and handed to admission again under their
    /// own key.
    pub requeued: Vec<RunKey>,
    /// The new Runs that dispatch the Tasks of the other interrupted Runs
    /// once more, and those of the Runs that never got their retry. One no
    /// route takes stays QUEUED.
    pub dispatched: Vec<RunKey>,
    /// The interrupted Runs whose worktree was saved as a patch and reset.
    pub reset: Vec<RunKey>,
    /// The interrupted Runs whose worktree is still being reset, which the
    /// boot does not wait for.
    pub late: Vec<RunKey>,
    /// Where each Batch loop not landed continues.
    pub continuations: Vec<Continuation>,
}

/// Recovers every repository of `hub`'s registry whose log names a Run or a
/// submitted plan, after it removed the Run homes no Run reads any more and
/// took up the login pauses of all of them; the plans come last. The
/// repositories recover at the same time, as the hub serves no request
/// before the last one is done. A repository that cannot be opened or
/// recovered is logged and left for its first request, which serves it as
/// before.
pub async fn at_boot(hub: &Arc<Hub>) {
    hub.workers.remove_unnamed_homes().await;
    let entries = match hub.registry.list() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(?error, "recovery skipped: the registry cannot be read");
            return;
        }
    };
    let mut opened = Vec::new();
    let mut pauses = Vec::new();
    for entry in entries {
        let repo = eawf_layout::Repo {
            main_root: entry.main_root.clone(),
            class: eawf_layout::Class::Managed,
        };
        let log = repo.runtime_path(RuntimeKind::Log);
        match tokio::task::spawn_blocking(move || names_work(&log)).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(project = entry.code.as_str(), %error, "the look for Runs did not finish");
            }
        }
        let state = match crate::resolve::repo_for(hub, &entry.main_root).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(
                    project = entry.code.as_str(),
                    ?error,
                    "recovery skipped: the repository did not open"
                );
                continue;
            }
        };
        match read_facts(&state).await {
            Ok(mut facts) => {
                pauses.extend(
                    std::mem::take(&mut facts.pauses)
                        .into_iter()
                        .map(|(at, pause)| Recorded {
                            state: Arc::clone(&state),
                            at,
                            pause,
                        }),
                );
                opened.push((entry.code, state, facts));
            }
            Err(error) => {
                tracing::error!(project = entry.code.as_str(), %error, "recovery failed");
            }
        }
    }
    login::restore(hub, pauses).await;
    let mut recovering = JoinSet::new();
    for (project, state, facts) in opened {
        let hub = Arc::clone(hub);
        recovering.spawn(async move {
            match recover_from(&hub, &state, facts).await {
                Ok(recovered) => tracing::info!(
                    project = project.as_str(),
                    marked = recovered.marked.len(),
                    resumed = recovered.resumed.len(),
                    requeued = recovered.requeued.len(),
                    dispatched = recovered.dispatched.len(),
                    reset = recovered.reset.len(),
                    late = recovered.late.len(),
                    "recovered"
                ),
                Err(error) => {
                    tracing::error!(project = project.as_str(), %error, "recovery failed");
                }
            }
            effect::at_boot(&hub, &state).await;
        });
    }
    while let Some(ended) = recovering.join_next().await {
        if let Err(error) = ended {
            tracing::error!(%error, "a recovery did not finish");
        }
    }
}

/// Whether the log folder `log` names a Run or a submitted plan: it holds a
/// segment of the run stream, or a state segment that created a Run, as a
/// Run that was never admitted leaves no line in the run stream, or that
/// holds a plan.
fn names_work(log: &Path) -> bool {
    let Ok(entries) = fs::read_dir(log) else {
        return false;
    };
    let mut states = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("run-") {
            return true;
        }
        if name.starts_with("state") && name.ends_with(".jsonl") {
            states.push(entry.path());
        }
    }
    states.into_iter().any(|path| {
        fs::File::open(path).is_ok_and(|file| {
            std::io::BufReader::new(file)
                .split(b'\n')
                .map_while(Result::ok)
                .any(|line| {
                    let line = String::from_utf8_lossy(&line);
                    line.contains("entity.created") && line.contains("\"RUN-")
                        || line.contains("plan.submitted")
                })
        })
    })
}

/// The run stream facts recovery decides on, read from the log.
#[derive(Debug, Default)]
struct Facts {
    /// The provider session each Run recorded, from `run.session`.
    sessions: BTreeMap<String, String>,
    /// The provider session of each Run's last `run.checkpoint`.
    checkpoints: BTreeMap<String, String>,
    /// The provider each Run opened on.
    providers: BTreeMap<String, eawf_store::record::Provider>,
    /// The provider session each Run's `run.open` names.
    opened: BTreeMap<String, String>,
    /// When each Run was last launched.
    launches: BTreeMap<String, UtcMillis>,
    /// How each Run that ended did, from its `run.status`.
    endings: BTreeMap<String, Ending>,
    /// Every login pause with its record's time, in log order.
    pauses: Vec<(UtcMillis, LoginPaused)>,
    /// The Runs that have their `known_limit` row.
    limited: BTreeSet<String>,
    /// Every journalled Batch step, in log order.
    steps: Vec<BatchStep>,
}

/// How a Run ended with an exit class.
#[derive(Debug)]
struct Ending {
    class: RunExitClass,
    /// When the record was written.
    at: UtcMillis,
    /// Whether recovery refused the Run's worktree, which a retry would be
    /// refused too.
    refused: bool,
}

impl Facts {
    /// The provider session `run` resumes from: its checkpoint's, else its
    /// recorded session.
    fn session(&self, run: &RunKey) -> Option<&String> {
        self.checkpoints
            .get(run.as_str())
            .or_else(|| self.sessions.get(run.as_str()))
    }

    /// The class the retried Run `run` ended with, which recovery took for
    /// `hub_restart` when the log holds none.
    fn class(&self, run: &RunKey) -> RunExitClass {
        self.endings
            .get(run.as_str())
            .map_or(RunExitClass::HubRestart, |ending| ending.class)
    }

    /// The commit of the last `committed` step of `task`.
    fn committed(&self, task: &TaskKey) -> Option<&ObjectId> {
        self.steps.iter().rev().find_map(|step| match &step.step {
            BatchStepDone::Committed(committed) if step.task.as_ref() == Some(task) => {
                Some(&committed.sha)
            }
            BatchStepDone::Committed(_)
            | BatchStepDone::Dispatched(_)
            | BatchStepDone::Reported(_)
            | BatchStepDone::Gated(_)
            | BatchStepDone::Audited(_)
            | BatchStepDone::Landed(_) => None,
        })
    }
}

/// Why a repository was not recovered.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    /// The run stream could not be read or a record not written.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The read of the run stream did not finish.
    #[error("the run stream read did not finish: {0}")]
    Joined(String),
}

/// Runs recovery over the repository `state` of `hub`: marks, decides each
/// interrupted Run's worktree, resumes or dispatches again, reads where
/// each Batch loop continues, files the notice of a hub restart and queues
/// each QUEUED Task Run again.
///
/// The Runs that resume or are dispatched again reach the scheduler only
/// after every interrupted Run of the repository is decided and the
/// notice is filed, so no Run of it is admitted before recovery's last
/// decision; the QUEUED ones follow them. A Run whose worktree cannot be
/// saved and reset ends with an error that says why. A reset too slow for a
/// boot goes on after this returned, and only the Runs of its Task wait for
/// it.
///
/// Returns what was done.
///
/// # Errors
///
/// Returns [`RecoveryError::Store`] when the run stream cannot be read, a
/// mark cannot be written or the notice not filed, and
/// [`RecoveryError::Joined`] when the read panicked. After a failed read
/// or mark nothing more is done; after a failed notice the decided Runs
/// still reach the scheduler.
pub async fn recover(hub: &Arc<Hub>, state: &Arc<RepoState>) -> Result<Recovered, RecoveryError> {
    let facts = read_facts(state).await?;
    recover_from(hub, state, facts).await
}

/// [`recover`] with the facts `facts` of the repository's run stream, which
/// nothing wrote to since they were read.
async fn recover_from(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: Facts,
) -> Result<Recovered, RecoveryError> {
    let mut recovered = Recovered::default();
    let (mut interrupted, queued, owed, reviewers) = {
        let alone = state.mutating().await;
        let runs = state.load_runs_locked(&alone).await?;
        let (running, mut interrupted, queued) = state.read(|index| {
            let mut running = Vec::new();
            let mut interrupted = Vec::new();
            let mut queued = Vec::new();
            for (key, status) in index.runs(runs) {
                let Ok(run) = key.parse::<RunKey>() else {
                    continue;
                };
                match status {
                    RunStatus::Running => running.push(run),
                    RunStatus::Interrupted => interrupted.push(run),
                    RunStatus::Queued => queued.push(run),
                    RunStatus::Suspended
                    | RunStatus::Completed
                    | RunStatus::Failed
                    | RunStatus::Cancelled => {}
                }
            }
            (running, interrupted, queued)
        });
        for run in running {
            let mut set = RunStatusSet::moved(run.clone(), RunStatus::Interrupted, None);
            set.cause = Some(RunStatusCause::HubRestart);
            write(state, Body::RunStatus(set)).await?;
            recovered.marked.push(run.clone());
            interrupted.push(run);
        }
        let reviewers: BTreeSet<String> = state.read(|index| {
            interrupted
                .iter()
                .chain(&queued)
                .filter(|run| review::is_reviewer(index, run, runs))
                .map(RunKey::to_string)
                .collect()
        });
        let created: BTreeMap<String, RunRecord> = state.read(|index| {
            index
                .created_rows()
                .filter_map(|row| match row {
                    EntityRow::Run(run) => Some((run.key.to_string(), run.clone())),
                    EntityRow::Track(_)
                    | EntityRow::Milestone(_)
                    | EntityRow::Batch(_)
                    | EntityRow::Task(_) => None,
                })
                .collect()
        });
        let interrupted: Vec<Interrupted> = interrupted
            .into_iter()
            .map(|run| {
                let row = created.get(run.as_str());
                Interrupted {
                    binding: row.map_or(RunBinding::Helper, |row| row.binding.clone()),
                    retry_of: row.and_then(|row| row.retry_of.clone()),
                    gone: false,
                    run,
                }
            })
            .collect();
        let queued: Vec<(RunRecord, TaskKey)> = queued
            .into_iter()
            .filter_map(|run| {
                let row = created.get(run.as_str())?.clone();
                let RunBinding::Task(task) = row.binding.clone() else {
                    return None;
                };
                Some((row, task))
            })
            .collect();
        let owed = state.read(|index| owed_a_retry(index, runs, &facts, &created));
        (interrupted, queued, owed, reviewers)
    };
    let instance = hub.workers.instance.clone();
    let project = state.project().clone();
    // A stop may take [`STOP_LIMIT`], so all of them run side by side.
    let reaps: Vec<JoinHandle<bool>> = interrupted
        .iter()
        .map(|interrupted| {
            let (instance, project) = (instance.clone(), project.clone());
            let run = interrupted.run.clone();
            tokio::spawn(async move { reap(&instance, &project, &run).await })
        })
        .collect();
    for (interrupted, reaped) in interrupted.iter_mut().zip(reaps) {
        interrupted.gone = reaped.await.unwrap_or_else(|error| {
            tracing::warn!(%error, "the reap did not finish");
            false
        });
    }
    // A reviewer Run ends here, before anything is done to the worktree it
    // read, which is that of the Run it worked for.
    let is_reviewer = |run: &RunKey| reviewers.contains(run.as_str());
    let (reviews, interrupted): (Vec<_>, Vec<_>) = interrupted
        .into_iter()
        .partition(|one| is_reviewer(&one.run));
    for one in reviews {
        if let Err(error) = end_kept(
            hub,
            state,
            &one.run,
            REVIEW_NOT_RESUMED,
            not_resumed(&one.run),
        )
        .await
        {
            tracing::error!(run = one.run.as_str(), %error, "the interrupted reviewer Run was not ended");
        }
    }
    let (reviews, queued): (Vec<_>, Vec<_>) = queued
        .into_iter()
        .partition(|(row, _)| is_reviewer(&row.key));
    for (row, _) in reviews {
        let message = not_resumed(&row.key);
        let ended =
            queue::end_unstarted(hub, state, &row.key, REVIEW_NOT_RESUMED, message, None).await;
        if let Err(error) = ended {
            tracing::error!(run = row.key.as_str(), %error, "the queued reviewer Run was not ended");
        }
    }
    #[cfg(any(windows, test))]
    if !interrupted.is_empty() || !queued.is_empty() || !owed.is_empty() {
        crate::worker::supervise::check_jail(&hub.workers, state.repo()).await;
    }
    let facts = Arc::new(facts);
    let (interrupted, behind) = one_per_task(hub, state, interrupted).await;
    let mut starts = Vec::new();
    let mut late: Vec<Late> = Vec::new();
    // A save may wait for its whole time limit on a file the Run left, so
    // all of them run at once, under one limit.
    let mut deciding = Vec::new();
    for interrupted in interrupted {
        let begun = begin(hub, state, &facts, &interrupted).await;
        deciding.push((interrupted, begun));
    }
    for (interrupted, begun) in deciding {
        match begun.saved(interrupted).await {
            Ok((interrupted, ready)) => {
                starts
                    .extend(decide(hub, state, &facts, &interrupted, ready, &mut recovered).await);
            }
            Err(slow) => late.push(*slow),
        }
    }
    for (run, first) in &behind {
        work_is_in(state, run, first).await;
    }
    recovered.continuations = journal::continuations(&facts.steps);
    for continuation in &recovered.continuations {
        tracing::info!(
            project = state.project().as_str(),
            batch = continuation.batch.as_str(),
            task = continuation.task.as_ref().map(TaskKey::as_str),
            next = ?continuation.next,
            "a Batch loop continues"
        );
    }
    let reported = if recovered.marked.is_empty() {
        Ok(())
    } else {
        let mut text = format!(
            "the hub restarted at {}; resumed {} Runs, dispatched {} again, {} worktrees reset (patches kept)",
            now_seconds(),
            recovered.resumed.len(),
            recovered.dispatched.len(),
            recovered.reset.len(),
        );
        if !late.is_empty() {
            let more = format!(", {} more resets go on (patches kept)", late.len());
            text.push_str(&more);
        }
        notice::file(state, Cause::HubRestarted, None, text)
            .await
            .map(drop)
    };
    for (row, task) in queued {
        // A status that is not read is read again after the reset.
        if let Some(late) = late.iter_mut().find(|late| late.task == task)
            && in_work(state, &task).await.unwrap_or(true)
        {
            late.queued.push((row, task));
            continue;
        }
        if let Some(start) = take_queued(hub, state, &facts, row, &task).await {
            recovered.requeued.push(start.run.clone());
            starts.push(start);
        }
    }
    for (run, task) in owed {
        starts.extend(dispatch_again(hub, state, &facts, &task, &run, false, &mut recovered).await);
    }
    admit(hub, state, starts).await;
    for late in late {
        recovered.late.push(late.interrupted.run.clone());
        tokio::spawn(late.finish(Arc::clone(hub), Arc::clone(state), Arc::clone(&facts)));
    }
    reported?;
    Ok(recovered)
}

/// The Runs of `created` that failed on infrastructure and never got their
/// one retry, with their Tasks, as `facts` and `index` say: the last Run of
/// a Task still in work, itself no retry. A Task with a later Run went on
/// without the retry.
fn owed_a_retry(
    index: &Index,
    runs: RunsLoaded,
    facts: &Facts,
    created: &BTreeMap<String, RunRecord>,
) -> Vec<(RunKey, TaskKey)> {
    let mut last: BTreeMap<&str, (&RunRecord, &TaskKey)> = BTreeMap::new();
    for row in created.values() {
        if let RunBinding::Task(task) = &row.binding
            && !review::is_reviewer(index, &row.key, runs)
        {
            last.insert(task.as_str(), (row, task));
        }
    }
    let failed = |run: &RunKey| {
        facts.endings.get(run.as_str()).is_some_and(|ending| {
            ending.class.policy() == ExitPolicy::InfrastructureRetry && !ending.refused
        })
    };
    last.into_values()
        .filter(|(row, task)| {
            row.retry_of.is_none() && failed(&row.key) && is_in_work(index, runs, task)
        })
        .map(|(row, task)| (row.key.clone(), task.clone()))
        .collect()
}

/// The `run.error` code of a Run that did not go on as another Run of its
/// Task did.
const TASK_HAS_ANOTHER_RUN: &str = "task_has_another_run";

/// The message of a [`TASK_HAS_ANOTHER_RUN`] error for the Run `other` of
/// `task`.
fn another_goes_on(task: &TaskKey, other: &RunKey) -> String {
    format!("{TASK_HAS_ANOTHER_RUN}: {other} goes on for {task}, whose Runs share one worktree")
}

/// Ends each Run of `interrupted` whose Task has a later one there, before
/// anything is done to the worktree both worked in: the work of both stays
/// in it, and is in the patch when the later one's worktree is reset.
///
/// Returns the others, and each Run that has a later one with that one. A
/// Run whose end cannot be written is logged and left for the next start.
async fn one_per_task(
    hub: &Hub,
    state: &RepoState,
    interrupted: Vec<Interrupted>,
) -> (Vec<Interrupted>, Vec<(RunKey, RunKey)>) {
    let mut last: BTreeMap<String, RunKey> = BTreeMap::new();
    let shares = |interrupted: &Interrupted| match &interrupted.binding {
        RunBinding::Task(task) => Some(task.clone()),
        RunBinding::Job(_) | RunBinding::Helper => None,
    };
    for one in &interrupted {
        if let Some(task) = shares(one) {
            let last = last
                .entry(task.to_string())
                .or_insert_with(|| one.run.clone());
            if last.as_str() < one.run.as_str() {
                *last = one.run.clone();
            }
        }
    }
    let mut kept = Vec::new();
    let mut behind = Vec::new();
    for one in interrupted {
        let later = shares(&one).and_then(|task| {
            let last = last.get(task.as_str()).filter(|last| **last != one.run)?;
            Some((another_goes_on(&task, last), last.clone()))
        });
        let Some((message, last)) = later else {
            kept.push(one);
            continue;
        };
        if let Err(error) = end_kept(hub, state, &one.run, TASK_HAS_ANOTHER_RUN, message).await {
            tracing::error!(run = one.run.as_str(), %error, "the interrupted Run was not ended");
        }
        behind.push((one.run, last));
    }
    (kept, behind)
}

/// The `run.error` code of a reviewer Run a hub start found not ended.
const REVIEW_NOT_RESUMED: &str = "review_not_resumed";

/// The message of a [`REVIEW_NOT_RESUMED`] error for the reviewer Run `run`.
fn not_resumed(run: &RunKey) -> String {
    format!(
        "{REVIEW_NOT_RESUMED}: the hub that waited for the verdict of {run} is gone; the Run it reviewed for asks again"
    )
}

/// Ends the interrupted Run `run`, whose worktree another Run of its Task
/// has: a `run.error` with `code` and `message`, then FAILED with exit class
/// `hub_restart` and disposition `keep`, its Run home removed. Nothing is
/// done to the worktree.
///
/// # Errors
///
/// Returns the store's refusal of a record.
async fn end_kept(
    hub: &Hub,
    state: &RepoState,
    run: &RunKey,
    code: &str,
    message: String,
) -> Result<(), StoreError> {
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
    set.exit_class = Some(RunExitClass::HubRestart);
    set.worktree_disposition = Some(WorktreeDisposition::Keep);
    hub.workers.remove_run_home(state.project(), run).await;
    let _alone = state.mutating().await;
    write(
        state,
        Body::RunError(RunError {
            run: run.clone(),
            code: code.to_owned(),
            class: ErrorSide::Hub,
            message,
            diagnostic_ref: None,
        }),
    )
    .await?;
    write(state, Body::RunStatus(set)).await
}

/// Takes up the QUEUED Run `row` of `task`: it goes back to admission, or
/// ends where it is [`not_to_start`]. A failure is logged and leaves it
/// QUEUED for the next start.
///
/// Returns its start; `None` when it does not start now.
async fn take_queued(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    row: RunRecord,
    task: &TaskKey,
) -> Option<Start> {
    let (code, message) = match not_to_start(state, &row.key, task).await {
        Ok(None) => return requeue(hub, state, facts, &row.key, row.retry_of, task, false).await,
        Ok(Some(why)) => why,
        Err(error) => {
            tracing::error!(run = row.key.as_str(), %error, "the Runs of the Run's Task were not read");
            return None;
        }
    };
    if let Some(failed) = &row.retry_of {
        // The last hub may have kept it for this retry.
        hub.workers.remove_run_home(state.project(), failed).await;
    }
    if let Err(error) = queue::end_unstarted(hub, state, &row.key, code, message, None).await {
        tracing::error!(run = row.key.as_str(), %error, "the queued Run was not ended");
    }
    None
}

/// Returns why the QUEUED Run `run` of `task` is not to start, as the code
/// and message of a `run.error`: its Task no longer waits for it, or has
/// another Run that began or was queued before it. `None` when it is.
///
/// # Errors
///
/// Returns the store's error when the run stream cannot be read.
async fn not_to_start(
    state: &RepoState,
    run: &RunKey,
    task: &TaskKey,
) -> Result<Option<(&'static str, String)>, StoreError> {
    if !in_work(state, task).await? {
        return Ok(Some(queue::moved_on(task)));
    }
    let alone = state.mutating().await;
    let others = others_left(state, &alone, run, task).await?;
    Ok(others
        .iter()
        .find(|(other, status)| *status != RunStatus::Queued || other.as_str() < run.as_str())
        .map(|(other, _)| (TASK_HAS_ANOTHER_RUN, another_goes_on(task, other))))
}

/// The Runs of `task` other than `run` that have not ended, with their
/// status, but for reviewer Runs, under the repository's mutation guard
/// `alone`.
///
/// # Errors
///
/// Returns the store's error when the run stream cannot be read.
async fn others_left(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    run: &RunKey,
    task: &TaskKey,
) -> Result<Vec<(RunKey, RunStatus)>, StoreError> {
    let runs = state.load_runs_locked(alone).await?;
    let mut others = state.read(|index| crate::ops::dispatch::runs_of(index, runs, task));
    others.retain(|(other, status)| other != run && !is_terminal(*status));
    Ok(others)
}

/// Whether `task` still waits for the work of its last Run, as its status in
/// `state` says now: only then does that Run go on or get a retry.
///
/// # Errors
///
/// Returns the store's error when the run stream cannot be read.
pub(crate) async fn in_work(state: &RepoState, task: &TaskKey) -> Result<bool, StoreError> {
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    Ok(state.read(|index| is_in_work(index, runs, task)))
}

/// [`in_work`] on `index`.
fn is_in_work(index: &Index, runs: RunsLoaded, task: &TaskKey) -> bool {
    match index.status(&EntityRef::Task(task.clone()), runs) {
        Some(CurrentStatus::Known(EntityStatus::Task(status))) => awaits_a_run(status),
        // A status of 0.7.4 this version does not know may be a closed one.
        Some(CurrentStatus::Known(_) | CurrentStatus::Legacy(_)) => false,
        None => true,
    }
}

/// Whether a Task in `status` still waits for the work of its last Run, so
/// that a retry the Run is owed would not work against what was decided
/// since.
const fn awaits_a_run(status: TaskStatus) -> bool {
    match status {
        // A dispatch takes a Task in any of these.
        TaskStatus::Draft | TaskStatus::Planned | TaskStatus::Claimed | TaskStatus::Running => true,
        // Its work was put off, is done, or is given up.
        TaskStatus::Deferred
        | TaskStatus::ReadyToIntegrate
        | TaskStatus::Completed
        | TaskStatus::Failed
        | TaskStatus::Cancelled
        | TaskStatus::Dropped => false,
    }
}

/// Hands each Run of `starts` to the scheduler, in decision order. A Run
/// the scheduler refuses now stays queued and is logged, and one a cancel
/// ended meanwhile is left out.
async fn admit(hub: &Arc<Hub>, state: &Arc<RepoState>, starts: Vec<Start>) {
    for start in starts {
        let run = start.run.clone();
        let channels = match hub.workers.register_waiting(state, &run).await {
            Ok(Some(channels)) => channels,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the Run was not queued");
                continue;
            }
        };
        if let Err(refusal) = hub
            .scheduler
            .submit(hub, Arc::clone(state), start, channels)
            .await
        {
            tracing::info!(run = run.as_str(), ?refusal, "the Run waits for admission");
        }
    }
}

/// How long the stop of a Run's scopes may take: systemd kills what has not
/// ended 90 s after it was asked to.
#[cfg(target_os = "linux")]
const STOP_LIMIT: Duration = Duration::from_secs(100);

/// Stops every transient user scope of the Run `run` of the repository
/// `project` under `instance` that outlived the hub that launched it, so no
/// Run resumes or is dispatched again while its old process tree lives. A
/// scope that is gone needs nothing; a stop that fails or runs past
/// [`STOP_LIMIT`] is logged.
///
/// An earlier build named a scope with no project, so one of those is
/// stopped for the Run key alone: no hub of this build starts one, so it is
/// no live Run's.
///
/// Returns whether every process of the Run is known to be gone, whichever
/// name its scope has.
#[cfg(target_os = "linux")]
pub(crate) async fn reap(
    instance: &eawf_layout::Instance,
    project: &ProjectCode,
    run: &RunKey,
) -> bool {
    let pattern = eawf_jail::scope_pattern(instance, project, run);
    // The launch part, nanoseconds since 1970, is matched digit by digit: a
    // `*` also matches the scopes of a project whose code starts as a Run
    // key.
    let unnamed = format!(
        "eawf-{}-{run}-{}.scope",
        instance.as_str(),
        "[0-9]".repeat(19)
    );
    let mut stop = eawf_layout::process::command("systemctl");
    stop.args(["--user", "stop", &pattern, &unnamed])
        .stdin(std::process::Stdio::null());
    let stopped = tokio::process::Command::from(stop)
        .kill_on_drop(true)
        .output();
    let stopped = tokio::time::timeout(STOP_LIMIT, stopped)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()));
    is_gone(run, stopped)
}

/// Whether every process of `run` is gone, as the `systemctl stop` of its
/// scopes that gave `stopped` says. A failure is logged.
#[cfg(target_os = "linux")]
fn is_gone(run: &RunKey, stopped: std::io::Result<std::process::Output>) -> bool {
    match stopped {
        Ok(output) if output.status.success() => return true,
        Ok(output) => tracing::warn!(
            run = run.as_str(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "the Run's scopes were not stopped"
        ),
        Err(error) => {
            tracing::warn!(run = run.as_str(), %error, "systemctl did not start or did not end");
        }
    }
    false
}

/// Off Linux no record names a Run's process tree yet, so none is reaped or
/// known to be gone.
#[cfg(not(target_os = "linux"))]
#[expect(clippy::unused_async, reason = "only Linux has scopes to stop")]
pub(crate) async fn reap(
    _instance: &eawf_layout::Instance,
    _project: &ProjectCode,
    _run: &RunKey,
) -> bool {
    false
}

/// A Run the last hub left in work.
struct Interrupted {
    run: RunKey,
    binding: RunBinding,
    /// The Run it retries, when it is a retry.
    retry_of: Option<RunKey>,
    /// Whether every process of the Run is known to be gone.
    gone: bool,
}

/// What [`begin`] found for an interrupted Run.
enum Begun {
    /// A Task Run that resumes its provider session.
    Resumes(Box<Start>),
    /// A Task Run whose worktree is being saved and reset.
    Saves(JoinHandle<Result<Option<Reset>, Unsaved>>),
    /// A Run with no worktree to save.
    NoWorktree,
}

/// An interrupted Run that waits for nothing any more.
enum Ready {
    /// A Task Run that resumes its provider session.
    Resumes(Box<Start>),
    /// A Run that ends, with what became of its worktree.
    Ends(Result<WorktreeDisposition, Unsaved>),
}

impl Begun {
    /// Waits until the worktree of `interrupted` is saved, where this does
    /// that, and its reset has ended or run past the limit of a boot.
    ///
    /// # Errors
    ///
    /// Returns what is left to do when the reset ran past that limit.
    async fn saved(self, interrupted: Interrupted) -> Result<(Interrupted, Ready), Box<Late>> {
        let saving = match self {
            Self::Saves(saving) => saving,
            Self::Resumes(start) => return Ok((interrupted, Ready::Resumes(start))),
            Self::NoWorktree => {
                let ends = Ready::Ends(Ok(WorktreeDisposition::NoWorktree));
                return Ok((interrupted, ends));
            }
        };
        let saved = saving
            .await
            .unwrap_or_else(|error| Err(Unsaved::failed(&error)));
        match (saved, &interrupted.binding) {
            (Ok(Some(reset)), RunBinding::Task(task)) => Err(Box::new(Late {
                task: task.clone(),
                interrupted,
                reset,
                queued: Vec::new(),
            })),
            (saved, _) => {
                let ends = Ready::Ends(saved.map(|_| WorktreeDisposition::ResetSaved));
                Ok((interrupted, ends))
            }
        }
    }
}

/// A Run whose worktree is saved and too slow to reset for a boot to wait.
struct Late {
    /// The Run's Task.
    task: TaskKey,
    interrupted: Interrupted,
    reset: Reset,
    /// The Runs of the same Task that are QUEUED.
    queued: Vec<(RunRecord, TaskKey)>,
}

impl Late {
    /// Finishes the reset, decides the Runs of the Task and hands those that
    /// start to the scheduler. A Run a cancel ended meanwhile stays ended. A
    /// hub that stops before the end leaves the Runs INTERRUPTED for the
    /// next.
    async fn finish(self, hub: Arc<Hub>, state: Arc<RepoState>, facts: Arc<Facts>) {
        let Self {
            interrupted,
            reset,
            queued,
            ..
        } = self;
        let (hub, state) = (&hub, &state);
        let mut recovered = Recovered::default();
        let mut starts = Vec::new();
        // Nothing is saved or reset after this: a new Run may work there from
        // here on.
        let ended = finished(reset).await;
        if !has_ended(state, &interrupted.run).await {
            let ready = Ready::Ends(ended);
            starts.extend(decide(hub, state, &facts, &interrupted, ready, &mut recovered).await);
        } else if let Err(unsaved) = &ended
            && let Err(error) = write_unsaved(state, &interrupted, unsaved).await
        {
            // A cancel ended the Run, and its work is still only in the patch.
            tracing::error!(run = interrupted.run.as_str(), %error, "the unfinished reset was not recorded");
        }
        for (row, task) in queued {
            starts.extend(take_queued(hub, state, &facts, row, &task).await);
        }
        admit(hub, state, starts).await;
        tracing::info!(
            project = state.project().as_str(),
            run = interrupted.run.as_str(),
            dispatched = recovered.dispatched.len(),
            reset = recovered.reset.len(),
            "a late reset is done"
        );
    }
}

/// Runs `reset` to its end or its limit.
async fn finished(reset: Reset) -> Result<WorktreeDisposition, Unsaved> {
    let ran = tokio::task::spawn_blocking(move || reset.run(LIMITS.finish)).await;
    let ran = ran.unwrap_or_else(|error| Err(Unsaved::failed(&error)));
    ran.map(|()| WorktreeDisposition::ResetSaved)
}

/// Whether `run` ended since recovery found it interrupted, as a cancel
/// ends it.
async fn has_ended(state: &RepoState, run: &RunKey) -> bool {
    let alone = state.mutating().await;
    match queue::ended(state, &alone, run).await {
        Ok(ended) => ended.is_some(),
        Err(error) => {
            tracing::error!(run = run.as_str(), %error, "the status of the Run was not read");
            false
        }
    }
}

/// Begins the decision on `interrupted`: a Task Run with a provider session
/// resumes while its Task is in work, and any other has the save of its
/// worktree started where it has one.
async fn begin(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    interrupted: &Interrupted,
) -> Begun {
    let run = &interrupted.run;
    let RunBinding::Task(task) = &interrupted.binding else {
        return Begun::NoWorktree;
    };
    // With the status unread its work is saved, and the Run does not go on.
    let goes_on = in_work(state, task).await.unwrap_or_else(|error| {
        tracing::error!(run = run.as_str(), %error, "the status of the Run's Task was not read");
        false
    });
    if goes_on
        && let Some(session) = facts.session(run)
        && let Some(start) = resume(hub, state, facts, task, interrupted, session).await
    {
        return Begun::Resumes(Box::new(start));
    }
    let tree = state.repo().worktree(&task.as_str().to_lowercase());
    if !tree.exists() {
        return Begun::NoWorktree;
    }
    let folder = state.repo().runtime(RuntimeKind::Recovery);
    let main = state.repo().main_root.clone();
    let target = facts.committed(task).cloned();
    let (task, run, gone) = (task.clone(), run.clone(), interrupted.gone);
    Begun::Saves(tokio::task::spawn_blocking(move || {
        let folder = folder.map_err(|error| Unsaved::failed(&error))?;
        save_and_reset(&Save {
            main: &main,
            path: &tree,
            task: &task,
            target: target.as_ref(),
            run: &run,
            patch: &folder.join(format!("{run}.patch")),
            gone,
            late: goes_on,
            limit: LIMITS.call,
        })
    }))
}

/// Finishes the decision on `interrupted` that `ready` holds: a Run that
/// resumes goes on; any other, once its worktree is saved, fails
/// `hub_restart`, and a Task Run's Task that is still in work is dispatched
/// once more, unless the Run was that retry itself, which leaves a notice
/// instead. One whose worktree was not saved ends with an error that says
/// why, and with no retry when [`Unsaved::keeps_the_worktree`].
///
/// Returns the start of the Run that resumes or dispatches the Task once
/// more, for the scheduler; `None` when no Run is to start.
async fn decide(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    interrupted: &Interrupted,
    ready: Ready,
    recovered: &mut Recovered,
) -> Option<Start> {
    let run = &interrupted.run;
    let saved = match ready {
        Ready::Resumes(start) => {
            recovered.resumed.push(run.clone());
            return Some(*start);
        }
        Ready::Ends(saved) => saved,
    };
    if matches!(saved, Ok(WorktreeDisposition::ResetSaved)) {
        recovered.reset.push(run.clone());
    }
    if let Err(unsaved) = &saved {
        tracing::warn!(run = run.as_str(), %unsaved, "the worktree was not saved and reset");
        if unsaved.keeps_the_worktree() {
            if let Err(error) = end_unsaved(hub, state, interrupted, unsaved).await {
                tracing::error!(run = run.as_str(), %error, "the interrupted Run was not ended");
            }
            return None;
        }
    }
    if let (RunBinding::Task(task), Some(of)) = (&interrupted.binding, &interrupted.retry_of) {
        // Filed first: a hub that stops in between finds the Run
        // interrupted again and files it in place.
        let first = (of.clone(), facts.class(of));
        let second = (run, RunExitClass::HubRestart);
        if let Err(error) = exit::give_up(state, task, &first, second, MEMORY_MAX_BYTES).await {
            tracing::error!(run = run.as_str(), %error, "the dispatch failure notice was not filed");
        }
    }
    let ended = match &saved {
        Ok(disposition) => fail(hub, state, interrupted, *disposition).await,
        Err(unsaved) => end_unsaved(hub, state, interrupted, unsaved).await,
    };
    match ended {
        Ok(true) => {}
        // A cancel came first.
        Ok(false) => return None,
        Err(error) => {
            tracing::error!(run = run.as_str(), %error, "the interrupted Run was not ended");
            return None;
        }
    }
    match &interrupted.binding {
        RunBinding::Task(task) if interrupted.retry_of.is_none() => {
            match in_work(state, task).await {
                Ok(true) => {
                    dispatch_again(hub, state, facts, task, run, interrupted.gone, recovered).await
                }
                Ok(false) => None,
                Err(error) => {
                    tracing::error!(run = run.as_str(), %error, "the status of the Run's Task was not read");
                    not_retried(state, task, run, &error.to_string()).await;
                    None
                }
            }
        }
        RunBinding::Task(_) | RunBinding::Job(_) | RunBinding::Helper => None,
    }
}

/// Builds the start that hands the Run of `interrupted`, bound to `task`,
/// back to admission under its own key, resuming the provider session
/// `session` on the provider it opened on; its supervisor writes the
/// return to RUNNING with disposition `keep`. A retry stays its Task's one
/// retry.
///
/// Returns the start; `None` when no route of that provider can take the
/// Run now, which leaves it for a dispatch once more.
async fn resume(
    hub: &Hub,
    state: &RepoState,
    facts: &Facts,
    task: &TaskKey,
    Interrupted {
        run,
        retry_of,
        gone,
        ..
    }: &Interrupted,
    session: &str,
) -> Option<Start> {
    let mut start =
        match crate::ops::dispatch::start_for(hub, state, task, run.clone(), *gone).await {
            Ok(start) => start,
            Err(no_start) => {
                tracing::info!(run = run.as_str(), ?no_start, "no route resumes the Run");
                return None;
            }
        };
    let opened = facts.providers.get(run.as_str()).copied();
    if opened.is_some_and(|provider| provider != store_provider(start.route.provider)) {
        tracing::info!(run = run.as_str(), "the Run's provider takes no Run now");
        return None;
    }
    start.resume = Some(session.to_owned());
    start.limited = facts.limited.contains(run.as_str());
    start.retry_of = retry_of.clone().map(|of| Retry {
        class: facts.class(&of),
        of,
        left: Left::default(),
    });
    Some(start)
}

/// The `run.error` code of a QUEUED Run whose Task a guard of the dispatch
/// holds.
const GUARD_FAILED: &str = "transition_guard_failed";

/// Claims the PLANNED `task` for its QUEUED Run `run`, once the guards of a
/// dispatch hold: the Run was made by hand, or the last hub stopped between
/// the Run and its claim. No guard is checked for a Task that is CLAIMED or
/// RUNNING, as one was for its claim. A Run of a Task without a Batch claims
/// nothing.
///
/// Returns the refusal of the guard that does not hold, with nothing written.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or of the claim.
async fn claim(
    state: &RepoState,
    run: &RunKey,
    task: &TaskKey,
) -> Result<Option<DomainError>, StoreError> {
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    let refused = state.read(|index| {
        let claimed = matches!(
            task_status::task_status(index, task, runs),
            Some(TaskStatus::Claimed | TaskStatus::Running)
        );
        if claimed {
            None
        } else {
            crate::ops::dispatch::guarded(index, runs, state.project(), task).err()
        }
    });
    if refused.is_none() {
        task_status::follow(state, &alone, run, RunMove::Created).await?;
        queue::clear_missing_retry(state, task, run).await;
    }
    Ok(refused)
}

/// Builds the start that hands the QUEUED Run `run` of `task` back to
/// admission under its own key. A Run that wrote its opening keeps the
/// session it named there. A retry of `retry_of` stays its Task's one retry
/// and starts a new session; when an expired login ended the Run it retries
/// and the last hub stopped before it asked for a new one, admission on the
/// login pauses and the question is raised first, unless the login was
/// renewed since that Run was launched. `gone` says whether every process of
/// the Task's earlier Runs is known to be gone.
///
/// Returns the start; `None` when a guard of the dispatch holds its Task,
/// which ends the Run, and when no route can take the Run now, or only
/// another provider than its opening names, which leaves it QUEUED with a
/// notice, for a cancel or the next start.
async fn requeue(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    run: &RunKey,
    retry_of: Option<RunKey>,
    task: &TaskKey,
    gone: bool,
) -> Option<Start> {
    if let Some(failed) = &retry_of {
        // The last hub kept it for the retry and stopped before it moved it.
        hub.workers.remove_run_home(state.project(), failed).await;
    }
    match claim(state, run, task).await {
        Ok(None) => {}
        Ok(Some(refused)) => {
            let message = format!(
                "{} ({}: {})",
                refused.message,
                refused.guard.unwrap_or_default(),
                refused.remediation
            );
            let ended = queue::end_unstarted(hub, state, run, GUARD_FAILED, message, None).await;
            if let Err(error) = ended {
                tracing::error!(run = run.as_str(), %error, "the queued Run was not ended");
            }
            return None;
        }
        Err(error) => {
            stays_queued(state, run, &format!("its Task was not claimed: {error}")).await;
            return None;
        }
    }
    let mut start = match crate::ops::dispatch::start_for(hub, state, task, run.clone(), gone).await
    {
        Ok(start) => start,
        Err(no_start) => {
            stays_queued(state, run, &reason(no_start)).await;
            return None;
        }
    };
    let provider = facts.providers.get(run.as_str());
    if provider.is_some_and(|provider| *provider != store_provider(start.route.provider)) {
        stays_queued(state, run, "the provider it opened on takes no Run now").await;
        return None;
    }
    start.opened = facts.opened.get(run.as_str()).cloned();
    start.limited = facts.limited.contains(run.as_str());
    if let Some(of) = retry_of {
        let class = facts.class(&of);
        if let Some(ending) = facts.endings.get(of.as_str())
            && class == RunExitClass::LoginExpired
            // The hub goes on when a launch record is not written, so its
            // Run may have none.
            && !login::renewed_since(
                hub,
                start.auth,
                facts.launches.get(of.as_str()).unwrap_or(&ending.at),
            )
            && !login::asked_since(hub, &ending.at).await
        {
            login::before_retry(hub, state, &start, class).await;
        }
        start.retry_of = Some(Retry {
            of,
            class,
            left: Left::default(),
        });
    }
    Some(start)
}

/// The text of `no_start` for the operator: what is wrong and what corrects
/// it.
pub(crate) fn reason(no_start: NoStart) -> String {
    match no_start {
        NoStart::Refused(Refusal::Domain(error)) => {
            format!("{} ({})", error.message, error.remediation)
        }
        NoStart::Refused(refusal) => format!("{refusal:?}"),
        NoStart::Session(cause) => format!("no provider takes it ({cause:?})"),
    }
}

/// Files the notice that the Run `run` of `state` stays QUEUED for `reason`,
/// in place of the one an earlier start filed. A notice that cannot be filed
/// is logged.
async fn stays_queued(state: &RepoState, run: &RunKey, reason: &str) {
    tracing::warn!(run = run.as_str(), reason, "the Run stays queued");
    let text = format!(
        "{run} stays queued: {reason}; correct that and restart the hub, or cancel it with eawf run cancel {run}"
    );
    let filed = match queue::run_urn(state.project(), run) {
        Ok(subject) => notice::file(state, Cause::AdmissionWaiting, Some(subject), text)
            .await
            .map(drop)
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = filed {
        tracing::error!(run = run.as_str(), %error, "the notice of the queued Run was not filed");
    }
}

/// Opens a new Run that dispatches `task` once more, retrying `failed`,
/// which failed on infrastructure; this is the Task's one infrastructure
/// retry. A retry that cannot be written ends as [`not_retried`] says.
/// `gone` is as for [`requeue`].
///
/// Returns the new Run's start, for the scheduler; `None` when it was not
/// written, as when the Task has another Run that goes on, or no route takes
/// it now, which leaves it QUEUED with a notice.
async fn dispatch_again(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    task: &TaskKey,
    failed: &RunKey,
    gone: bool,
    recovered: &mut Recovered,
) -> Option<Start> {
    let opened = {
        // Under one guard, as after a late reset the hub serves dispatches.
        let alone = state.mutating().await;
        match others_left(state, &alone, failed, task).await {
            Ok(others) if others.is_empty() => exit::open_retry(state, &alone, task, failed).await,
            Ok(_) => return None,
            Err(error) => Err(error.to_string()),
        }
    };
    match opened {
        Ok(run) => {
            recovered.dispatched.push(run.clone());
            requeue(hub, state, facts, &run, Some(failed.clone()), task, gone).await
        }
        Err(error) => {
            tracing::error!(run = failed.as_str(), %error, "the retry Run was not written");
            // The last hub may have kept it for the retry.
            hub.workers.remove_run_home(state.project(), failed).await;
            not_retried(state, task, failed, &error).await;
            None
        }
    }
}

/// Ends the wait of `task` for a retry of its Run `failed`, which was not
/// written for `reason`: the Task the Run worked for in a Batch is FAILED, and
/// a notice says so and what the operator can do. A write that fails is
/// logged; a Task that is not FAILED then gets its retry at the next start of
/// the hub, unless a plan holds it by then. A notice that stands already is
/// not filed again, as every start of the hub may come here for one Run.
pub(crate) async fn not_retried(state: &RepoState, task: &TaskKey, failed: &RunKey, reason: &str) {
    let status = {
        let alone = state.mutating().await;
        if let Err(error) = task_status::follow(state, &alone, failed, RunMove::Failed).await {
            tracing::error!(run = failed.as_str(), %error, "the status of the Run's Task was not written");
        }
        state.read(|index| {
            let status = task_status::task_status(index, task, index.runs_loaded()?)?;
            // Such a Run's Task is dispatched again only once it is PLANNED.
            let in_batch = index.run_batch(failed.as_str()).is_some();
            let held = crate::ops::dispatch::batch_since(index, task, failed).is_some();
            Some((status, in_batch, held))
        })
    };
    let next = match status {
        Some((_, _, true)) => {
            format!(
                "the Task is dispatched through the plan, with eawf run dispatch {task} once its guards hold"
            )
        }
        Some((TaskStatus::Failed, _, _)) => {
            format!("{task} is FAILED, and no command of this version moves a FAILED Task")
        }
        Some((TaskStatus::Claimed | TaskStatus::Running, true, _)) => {
            "restart the hub to try again".to_owned()
        }
        Some(_) | None => {
            format!("restart the hub to try again, or run eawf run dispatch {task}")
        }
    };
    let text = format!("{task} was not dispatched again after {failed} failed: {reason}; {next}");
    let filed = match queue::task_urn(state.project(), task) {
        Ok(subject) => {
            let key = notice::key(Cause::RetryNotWritten, Some(&subject));
            let stands = state.read(|index| {
                let filed = index
                    .runs_loaded()
                    .and_then(|runs| index.notices(runs).get(&key));
                filed.is_some_and(|notice| notice.text == text)
            });
            if stands {
                return;
            }
            notice::file(state, Cause::RetryNotWritten, Some(subject), text)
                .await
                .map(drop)
                .map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = filed {
        tracing::error!(task = task.as_str(), %error, "the notice of the missing retry was not filed");
    }
}

/// Writes the end of the Run of `interrupted`: FAILED with exit class
/// `hub_restart` and the worktree disposition `disposition`, after removing
/// its Run home, which no other Run takes up. Its Task fails with a Run that
/// was the retry.
///
/// Returns whether it did; a Run that ended meanwhile stays as it is.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn fail(
    hub: &Hub,
    state: &RepoState,
    interrupted: &Interrupted,
    disposition: WorktreeDisposition,
) -> Result<bool, StoreError> {
    let run = &interrupted.run;
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
    set.exit_class = Some(RunExitClass::HubRestart);
    set.worktree_disposition = Some(disposition);
    hub.workers.remove_run_home(state.project(), run).await;
    let alone = state.mutating().await;
    if queue::ended(state, &alone, run).await?.is_some() {
        return Ok(false);
    }
    write(state, Body::RunStatus(set)).await?;
    if interrupted.retry_of.is_some() {
        task_status::follow(state, &alone, run, RunMove::Failed).await?;
    }
    Ok(true)
}

/// Ends the interrupted Run `run`, whose worktree was not saved and reset
/// for the reason `unsaved`: a `run.error` that names it, then FAILED with
/// exit class `hub_restart`, its Run home removed. One that
/// [`Unsaved::keeps_the_worktree`] gets the disposition `keep`, which owes
/// the Task no retry; any other gets none, so the Task keeps its retry. The
/// Task fails with a Run that no retry follows.
///
/// Returns whether it did; a Run that ended meanwhile stays as it is.
///
/// # Errors
///
/// Returns the store's refusal of a record.
async fn end_unsaved(
    hub: &Hub,
    state: &RepoState,
    interrupted: &Interrupted,
    unsaved: &Unsaved,
) -> Result<bool, StoreError> {
    let run = &interrupted.run;
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
    set.exit_class = Some(RunExitClass::HubRestart);
    set.worktree_disposition = unsaved
        .keeps_the_worktree()
        .then_some(WorktreeDisposition::Keep);
    hub.workers.remove_run_home(state.project(), run).await;
    let alone = state.mutating().await;
    if queue::ended(state, &alone, run).await?.is_some() {
        return Ok(false);
    }
    write_unsaved(state, interrupted, unsaved).await?;
    write(state, Body::RunStatus(set)).await?;
    if interrupted.retry_of.is_some() || unsaved.keeps_the_worktree() {
        task_status::follow(state, &alone, run, RunMove::Failed).await?;
    }
    Ok(true)
}

/// Writes the `run.error` that says why the worktree of `interrupted` was
/// not saved and reset, and what the operator is to do where it waits.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn write_unsaved(
    state: &RepoState,
    interrupted: &Interrupted,
    unsaved: &Unsaved,
) -> Result<(), StoreError> {
    let code = match unsaved {
        Unsaved::Redirected(_) => WORKTREE_REDIRECTED,
        Unsaved::TimedOut { .. } => WORKTREE_TIMED_OUT,
        Unsaved::Failed { .. } => WORKTREE_NOT_SAVED,
    };
    let mut message = format!("{code}: {unsaved}");
    if unsaved.keeps_the_worktree()
        && let RunBinding::Task(task) = &interrupted.binding
    {
        let tree = state.repo().worktree(&task.as_str().to_lowercase());
        message.push_str("; ");
        message.push_str(&eawf_git::worktree::take_up_hint(&tree));
    }
    write(
        state,
        Body::RunError(RunError {
            run: interrupted.run.clone(),
            code: code.to_owned(),
            class: ErrorSide::Hub,
            message,
            diagnostic_ref: None,
        }),
    )
    .await
}

/// Files the notice that what was saved of the work of the interrupted Run
/// `run` is in the patches of `first`, an interrupted Run of the same Task
/// that was decided for both, as they left it in one worktree, and in those
/// an earlier start wrote for `run`. A notice that cannot be filed is logged.
async fn work_is_in(state: &RepoState, run: &RunKey, first: &RunKey) {
    let folder = state.repo().runtime_path(RuntimeKind::Recovery);
    let patches: Vec<PathBuf> = [first, run]
        .iter()
        .flat_map(|of| patches_of(&folder.join(format!("{of}.patch"))))
        .collect();
    if patches.is_empty() {
        return;
    }
    let text = format!(
        "{run} worked in the same worktree as {first}; what was saved of it is in {}",
        files(&patches)
    );
    let filed = match queue::run_urn(state.project(), run) {
        Ok(subject) => notice::file(state, Cause::HubRestarted, Some(subject), text)
            .await
            .map(drop)
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = filed {
        tracing::error!(run = run.as_str(), %error, "the notice of the Run's work was not filed");
    }
}

/// The `run.error` code of an interrupted Run whose worktree pointer files
/// were changed, or in whose worktree a file git reads is a FIFO.
const WORKTREE_REDIRECTED: &str = "worktree_redirected";

/// The `run.error` code of an interrupted Run on whose worktree a git call
/// ran past its limit.
const WORKTREE_TIMED_OUT: &str = "worktree_timed_out";

/// The `run.error` code of an interrupted Run whose worktree was not saved
/// and reset for any other reason.
const WORKTREE_NOT_SAVED: &str = "worktree_not_saved";

/// How long the git calls that save and reset a worktree may take.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Each call.
    call: Duration,
    /// A call of the reset that is run again after it was killed.
    finish: Duration,
}

/// The limits of a hub start. The tests that wait for their end wait less.
const LIMITS: Limits = if cfg!(test) {
    Limits {
        call: Duration::from_secs(12),
        finish: Duration::from_secs(12),
    }
} else {
    Limits {
        call: eawf_git::CALL_LIMIT,
        finish: eawf_git::worktree::ADD_LIMIT,
    }
};

/// Writes `body` and waits for its acknowledgement.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn write(state: &RepoState, body: Body) -> Result<(), StoreError> {
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body,
        })?
        .await
        .map(drop)
}

/// Reads the facts of `state`'s run stream recovery decides on.
///
/// # Errors
///
/// Returns the store's refusal of the stream and [`RecoveryError::Joined`]
/// when the read panicked.
async fn read_facts(state: &RepoState) -> Result<Facts, RecoveryError> {
    let log = state.repo().runtime_path(RuntimeKind::Log);
    tokio::task::spawn_blocking(move || {
        let mut facts = Facts::default();
        eawf_store::log::replay_runs(&log, |record| {
            let at = record.at;
            let Payload::Inline(body) = record.payload else {
                return;
            };
            match body {
                Body::RunSession(session) => {
                    facts
                        .sessions
                        .insert(session.run.to_string(), session.provider_session);
                }
                Body::RunCheckpoint(checkpoint) => {
                    facts
                        .checkpoints
                        .insert(checkpoint.run.to_string(), checkpoint.provider_session);
                }
                Body::RunOpen(open) => {
                    facts.providers.insert(open.run.to_string(), open.provider);
                    facts.opened.insert(open.run.to_string(), open.session_ref);
                }
                Body::RunLaunch(launch) => {
                    facts.launches.insert(launch.run.to_string(), at);
                }
                Body::RunError(error) => {
                    if error.code == "known_limit" {
                        facts.limited.insert(error.run.to_string());
                    }
                }
                Body::BatchStep(step) => facts.steps.push(step),
                Body::LoginPaused(pause) => facts.pauses.push((at, pause)),
                Body::RunStatus(set) => {
                    if let Some(class) = set.exit_class {
                        let refused = set.worktree_disposition == Some(WorktreeDisposition::Keep);
                        facts
                            .endings
                            .insert(set.run.to_string(), Ending { class, at, refused });
                    }
                }
                Body::SegmentOpen(_)
                | Body::MilestoneSealed(_)
                | Body::CriterionEvidence(_)
                | Body::TaskStatus(_)
                | Body::ImportAlias(_)
                | Body::LegacyEntity(_)
                | Body::LegacyDecision(_)
                | Body::LegacyRef(_)
                | Body::MemoryNote(_)
                | Body::EntityCreated(_)
                | Body::EntityEdited(_)
                | Body::EntityStatus(_)
                | Body::PlanSubmitted(_)
                | Body::PlanApplied(_)
                | Body::RecordAppended(_)
                | Body::EvidenceRecorded(_)
                | Body::RunPhase(_)
                | Body::Usage(_)
                | Body::RateLimit(_)
                | Body::RunStall(_)
                | Body::BudgetCrossing(_)
                | Body::CommitIntent(_)
                | Body::CommitDone(_)
                | Body::SandboxDecision(_)
                | Body::Notice(_)
                | Body::QuestionSet(_)
                | Body::JailPcCheck(_)
                | Body::RunReport(_) => {}
            }
        })
        .map(|()| facts)
    })
    .await
    .map_err(|error| RecoveryError::Joined(error.to_string()))?
    .map_err(RecoveryError::from)
}

/// Why an interrupted Run's worktree was not saved and reset.
#[derive(Debug, Clone, thiserror::Error)]
enum Unsaved {
    /// A pointer file of the worktree, its HEAD among them, no longer
    /// names the Task's own git directory or branch, or a file git opens
    /// there is no regular file. Holds the text that names the file, what it
    /// must be and what it is.
    #[error("{0}, so recovery left the worktree as it is")]
    Redirected(String),
    /// A git call ran past its limit and was killed, as in a slow
    /// repository.
    #[error("{call} did not end within {seconds} s and was killed; {work}")]
    TimedOut {
        /// The call, as `git diff`.
        call: String,
        /// The limit, in seconds.
        seconds: u64,
        /// Where the Run's uncommitted work is.
        work: Work,
    },
    /// The worktree could not be read, a git call failed or the patch
    /// could not be written.
    #[error("{detail}; {work}")]
    Failed {
        /// What failed.
        detail: String,
        /// As for [`Unsaved::TimedOut`].
        work: Work,
    },
}

/// Where an interrupted Run's uncommitted work is.
#[derive(Debug, Clone)]
enum Work {
    /// In the worktree, whose files are as the Run left them.
    Worktree,
    /// In a patch this recovery wrote.
    Saved(Saved),
    /// In the patches an earlier recovery wrote, if any: its reset or its git
    /// changed the worktree, or still does.
    Unknown(Vec<PathBuf>),
}

/// The patch that holds an interrupted Run's uncommitted work.
#[derive(Debug, Clone)]
struct Saved {
    /// The patch file.
    patch: PathBuf,
    /// The patches earlier recoveries of the Run wrote.
    earlier: Vec<PathBuf>,
    /// The commit the patch applies to.
    on: String,
}

/// Says where the work is and how to have it back in the worktree.
impl std::fmt::Display for Work {
    fn fmt(&self, text: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Worktree => text.write_str("the worktree was not reset and holds the Run's work"),
            Self::Saved(saved) => {
                write!(
                    text,
                    "the worktree may be reset in part, and the Run's uncommitted work is in {}: git reset --hard {} and then git apply of that file bring it back",
                    saved.patch.display(),
                    saved.on
                )?;
                if !saved.earlier.is_empty() {
                    let earlier = files(&saved.earlier);
                    write!(text, "; an earlier start saved what it found in {earlier}")?;
                }
                Ok(())
            }
            Self::Unknown(earlier) if earlier.is_empty() => {
                text.write_str("the state of the worktree is not known, and no patch was saved")
            }
            Self::Unknown(earlier) => write!(
                text,
                "the state of the worktree is not known, and the Run's uncommitted work is in {}",
                files(earlier)
            ),
        }
    }
}

/// The paths of `files` in one text.
fn files(files: &[PathBuf]) -> String {
    let named: Vec<String> = files
        .iter()
        .map(|file| file.display().to_string())
        .collect();
    named.join(" and ")
}

/// Returns the patches there are for the Run whose first one is `patch`, as
/// [`write_beside`] names them.
fn patches_of(patch: &Path) -> Vec<PathBuf> {
    std::iter::once(patch.to_path_buf())
        .chain((2_u32..).map(|number| patch.with_extension(format!("{number}.patch"))))
        .take_while(|file| file.exists())
        .collect()
}

impl Unsaved {
    /// A failure that says `detail`, before the patch was written.
    fn failed(detail: &impl ToString) -> Self {
        Self::Failed {
            detail: detail.to_string(),
            work: Work::Worktree,
        }
    }

    /// Adds that the work is in `saved`.
    fn with(self, saved: &Saved) -> Self {
        self.whose_work_is(Work::Saved(saved.clone()))
    }

    /// Adds where the work is.
    fn whose_work_is(self, work: Work) -> Self {
        match self {
            Self::TimedOut { call, seconds, .. } => Self::TimedOut {
                call,
                seconds,
                work,
            },
            Self::Failed { detail, .. } => Self::Failed { detail, work },
            Self::Redirected(detail) => Self::Redirected(detail),
        }
    }

    /// Adds the patches `earlier` that earlier recoveries of the Run wrote,
    /// when this one wrote none: the first of them began a reset.
    fn after(self, earlier: Vec<PathBuf>) -> Self {
        match self {
            Self::TimedOut {
                work: Work::Worktree,
                ..
            }
            | Self::Failed {
                work: Work::Worktree,
                ..
            } if !earlier.is_empty() => self.whose_work_is(Work::Unknown(earlier)),
            Self::Redirected(detail) if !earlier.is_empty() => Self::Redirected(format!(
                "{detail}, and an earlier start saved the Run's work in {}",
                files(&earlier)
            )),
            Self::TimedOut { .. } | Self::Failed { .. } | Self::Redirected(_) => self,
        }
    }

    /// Whether the worktree waits for the operator as it is and the Task is
    /// not dispatched again: a retry would be refused it, or commit what a
    /// reset in part left there. Only a timeout before the patch leaves a
    /// worktree a retry can go on in.
    const fn keeps_the_worktree(&self) -> bool {
        match self {
            Self::TimedOut { work, .. } => !matches!(work, Work::Worktree),
            Self::Redirected(_) | Self::Failed { .. } => true,
        }
    }
}

/// What [`save_and_reset`] works on.
#[derive(Debug)]
struct Save<'a> {
    /// The main checkout.
    main: &'a Path,
    /// The worktree's folder.
    path: &'a Path,
    /// The Task the worktree belongs to.
    task: &'a TaskKey,
    /// The Task's last committed step.
    target: Option<&'a ObjectId>,
    /// The interrupted Run.
    run: &'a RunKey,
    /// The patch file to write.
    patch: &'a Path,
    /// Whether every process of the Run is known to be gone.
    gone: bool,
    /// Whether a reset killed at its limit may be run once more after the
    /// boot, as for a Task that waits for the worktree.
    late: bool,
    /// How long each git call may take.
    limit: Duration,
}

/// Saves the uncommitted work of the worktree at `path` of `run`, a Run of
/// `task`, its untracked files included, as one patch file `patch`, then
/// resets the worktree and its Task branch to `target`, the Task's last
/// committed step, or to the point where the Task branch left the branch it
/// is named after when the Task has none. When that branch is gone, the
/// commit the main checkout `main` has checked out stands for it. When git
/// cannot read the commit of the step or of that branch, nothing is changed.
///
/// The worktree's pointer files are checked first, and its HEAD must name
/// the Task branch. The reset rewrites the index and the files with
/// `read-tree`, which moves no ref, and moves the Task branch by its full
/// name, so no other branch can move whatever the worktree's HEAD says.
/// The branch moves last. The patch applies to `target`, so it holds the
/// commits of the branch after that one as well, which no `committed` step
/// names, as when a hub stopped between a commit and that step: the journal
/// then holds the `commit.intent` of the last one, and its `commit.done` when
/// the hub came that far.
///
/// A lock file a git of the Run left in the worktree's own git directory
/// goes first, once no process of the Run is left to hold it. A git call of
/// the hub killed at its limit leaves none. Before the patch is written the
/// files are then as the Run left them. After it, a killed call of the reset
/// is to be run once more with a longer limit, as no Run may start in a
/// worktree reset in part. A patch an earlier recovery wrote is never
/// written over: this one then goes beside it, as `<run>.2.patch`.
///
/// The worktree gets a new index first, as the Run could mark a file in its
/// own so that git passes over the change; what the Run staged is then no
/// longer staged. The patch names the untracked files first, then holds the
/// diff against the Task branch with every untracked file as a new file, so
/// `git apply` restores the whole work. No filter runs, so a file with one is
/// saved and reset as raw content. A repository inside the worktree is named
/// and stays where it is.
///
/// A worktree that [`Unsaved::keeps_the_worktree`] is left, so that no Run of
/// the Task starts in it, whichever way it comes, before the operator took it
/// up again. So is one whose reset has begun, until it is done.
///
/// Returns the reset when it is to be run once more, which only a `late` one
/// is. It keeps every Run out of the worktree until it is dropped.
///
/// # Errors
///
/// Returns [`Unsaved::Redirected`] naming the changed pointer file before
/// any git call on the worktree, or the FIFO a call waited for,
/// [`Unsaved::TimedOut`] naming the call that ran past its limit and the
/// patch if it was written, and [`Unsaved::Failed`] with git's message when
/// a call fails, as for a Task branch that moved meanwhile, the file
/// system's when the patch cannot be written, or the name of a lock file
/// whose git may still run; the worktree is reset only after the patch is
/// written.
fn save_and_reset(save: &Save<'_>) -> Result<Option<Reset>, Unsaved> {
    let earlier = patches_of(save.patch);
    save_and_reset_held(save, &earlier).map_err(|unsaved| {
        let unsaved = unsaved.after(earlier);
        if unsaved.keeps_the_worktree()
            && let Err(error) = eawf_git::worktree::leave(save.path, &unsaved.to_string())
        {
            tracing::error!(run = save.run.as_str(), %error, "the worktree was not marked as left");
        }
        unsaved
    })
}

/// [`save_and_reset`] of a Run whose patches so far are `earlier`.
///
/// # Errors
///
/// As [`save_and_reset`].
fn save_and_reset_held(save: &Save<'_>, earlier: &[PathBuf]) -> Result<Option<Reset>, Unsaved> {
    let tree = match eawf_git::worktree::ensure_left(save.main, save.path, save.task) {
        Ok(tree) => tree,
        Err(error @ WorktreeError::Redirected { .. }) => {
            return Err(Unsaved::Redirected(error.to_string()));
        }
        Err(WorktreeError::Git(error)) => return Err(unsaved("git", error)),
        // That git may be what is left of a reset.
        Err(error @ (WorktreeError::Held { .. } | WorktreeError::Resetting { .. })) => {
            let work = Work::Unknown(earlier.to_vec());
            return Err(Unsaved::failed(&error).whose_work_is(work));
        }
        Err(error) => return Err(Unsaved::failed(&error)),
    };
    // No Run works in the worktree yet: recovery comes before every start.
    let held = eawf_git::hold(&tree.path).map_err(|error| Unsaved::failed(&error))?;
    if save.gone {
        eawf_git::worktree::clear_own_locks(&tree);
    } else if let Some(lock) = eawf_git::worktree::own_lock(&tree) {
        return Err(Unsaved::failed(&format!(
            "{} is there, and a process of the Run that holds it may still run",
            lock.display()
        )));
    }
    save_and_reset_branch(save, &tree, held, earlier).map_err(|error| match error {
        // The search costs too much to go before every save.
        Unsaved::TimedOut {
            work: Work::Worktree,
            ..
        } if let Some(file) = eawf_git::worktree::waiting_file(&tree.path, save.limit) => {
            Unsaved::Redirected(format!(
                "git waits for {}, which is no regular file",
                file.display()
            ))
        }
        Unsaved::TimedOut { .. } | Unsaved::Redirected(_) | Unsaved::Failed { .. } => error,
    })
}

/// Saves and resets the verified Task worktree `tree`, as
/// [`save_and_reset`] says.
///
/// # Errors
///
/// As [`save_and_reset`], but for the pointer files.
fn save_and_reset_branch(
    save: &Save<'_>,
    tree: &TaskWorktree,
    held: Hold,
    earlier: &[PathBuf],
) -> Result<Option<Reset>, Unsaved> {
    let &Save {
        main,
        task,
        target,
        run,
        patch,
        late,
        limit,
        ..
    } = save;
    let git = |dir: &Path, args: &[&str]| git(dir, args, limit);
    let branch = format!("refs/heads/{}", tree.branch);
    let current = text(&git(
        &tree.path,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )?);
    // `task_branch` names a Task branch after its base.
    let base = branch
        .strip_suffix(&format!("-{}", task.as_str().to_lowercase()))
        .unwrap_or(&branch);
    let tree = tree.path.as_path();
    // Before the index is made anew, as a commit git refuses to read is to
    // leave all of the worktree as the Run did.
    let target = match target {
        Some(target) => {
            let commit = format!("{}^{{commit}}", target.as_str());
            text(&git(tree, &["rev-parse", "--verify", &commit])?)
        }
        None => {
            let base = match eawf_git::repo::branch_commit(main, base, limit)
                .map_err(|error| unsaved("git rev-parse", error))?
            {
                Some(base) => base,
                None => text(&git(main, &["rev-parse", "--verify", "HEAD"])?),
            };
            text(&git(tree, &["merge-base", &current, &base])?)
        }
    };
    // The Run can mark a file in its index as unchanged or as left out, and
    // git then neither saves nor resets it. So the index is made anew, after
    // its names are read: it alone knows an ignored file the Run staged.
    let staged = names(&git(tree, &["ls-files", "-z"])?);
    git(tree, &["read-tree", &current])?;
    let known = names(&git(tree, &["ls-files", "-z"])?);
    let dropped: Vec<_> = staged.difference(&known).collect();
    let mut found = names(&git(
        tree,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?);
    for some in dropped.chunks(NAMES_PER_CALL) {
        let args = ["--literal-pathspecs", "ls-files", "--others", "-z", "--"].map(OsStr::new);
        let args: Vec<&OsStr> = args
            .into_iter()
            .chain(some.iter().map(|name| name.as_os_str()))
            .collect();
        let output = eawf_git::closed(tree, &args, limit);
        found.extend(names(&succeeded(&["ls-files", "--others"], output)?));
    }
    // git names a repository of its own as a folder. Its files stay where
    // they are, as the reset removes no untracked file, and no git runs in
    // it, as the Run wrote its configuration.
    let (nested, untracked): (Vec<OsString>, Vec<OsString>) = found
        .into_iter()
        .partition(|name| name.as_encoded_bytes().ends_with(b"/"));
    eawf_git::add(tree, &["--intent-to-add", "--force"], &untracked, limit)
        .map_err(|error| unsaved("git add", error))?;
    // It also writes what it learnt of the files into the new index, so the
    // reset leaves the unchanged ones alone.
    let diff = git(tree, &[&PATCH[..], &[&target]].concat())?;
    let mut saved = format!(
        "The uncommitted work of {run}, saved before its worktree was reset to {target}, to which it applies.\n"
    );
    if current != target {
        saved.push_str(&format!(
            "The commits of the Task branch up to {current}, which the reset takes off it, are in it too.\n"
        ));
    }
    if !untracked.is_empty() {
        saved.push_str("Untracked files, below as new files:\n");
        for name in &untracked {
            saved.push_str(&format!("  {}\n", name.to_string_lossy()));
        }
    }
    if !nested.is_empty() {
        saved.push_str("Repositories of their own, not below and left in the worktree:\n");
        for name in &nested {
            saved.push_str(&format!("  {}\n", name.to_string_lossy()));
        }
    }
    saved.push_str(
        "No git filter was run: each file is below as it stood in the worktree. Apply this with the repository's filters turned off.\n",
    );
    saved.push('\n');
    let mut bytes = saved.into_bytes();
    bytes.extend_from_slice(&diff);
    let reset = Reset {
        saved: Saved {
            patch: write_beside(patch, &bytes)?,
            earlier: earlier.to_vec(),
            on: target.clone(),
        },
        tree: tree.to_path_buf(),
        branch,
        current,
        target,
        _held: held,
    };
    // Said before the first file changes, for a hub that is killed meanwhile.
    let why = format!(
        "the reset of the worktree to {} did not end; {}",
        reset.target,
        Work::Saved(reset.saved.clone())
    );
    eawf_git::worktree::leave(&reset.tree, &why)
        .map_err(|error| Unsaved::failed(&format!("the reset was not begun: {error}")))?;
    match reset.run(limit) {
        Ok(()) => Ok(None),
        Err(error @ Unsaved::TimedOut { .. }) if late => {
            tracing::warn!(run = run.as_str(), %error, "the reset is run once more");
            Ok(Some(reset))
        }
        Err(error) => Err(error),
    }
}

/// The reset of a worktree whose work is saved.
#[derive(Debug)]
struct Reset {
    /// The worktree's folder.
    tree: PathBuf,
    /// The Task branch, by its full name.
    branch: String,
    /// The commit the branch is at.
    current: String,
    /// The commit to reset both to.
    target: String,
    /// The patch, which applies to `target`.
    saved: Saved,
    /// Keeps every new Run out of the worktree until the reset is over, also
    /// between its calls.
    _held: Hold,
}

impl Reset {
    /// Resets the files, then the branch, each call for at most `limit`.
    /// Running it again after it was killed changes nothing twice.
    ///
    /// # Errors
    ///
    /// Returns [`Unsaved::TimedOut`] when a call was killed at `limit` and
    /// [`Unsaved::Failed`] when one failed, both with the patch.
    fn run(&self, limit: Duration) -> Result<(), Unsaved> {
        let git = |args: &[&str]| git(&self.tree, args, limit);
        let (branch, target) = (self.branch.as_str(), self.target.as_str());
        let current = self.current.as_str();
        git(&["read-tree", "--reset", "-u", target]).map_err(|error| error.with(&self.saved))?;
        git(&["update-ref", "--no-deref", branch, target, current])
            .map(drop)
            .or_else(|error| {
                // One killed after it moved the branch did its work, and a
                // later one then finds the branch moved.
                match git(&["rev-parse", "--verify", branch]) {
                    Ok(at) if text(&at) == target => Ok(()),
                    Ok(_) | Err(_) => Err(error.with(&self.saved)),
                }
            })?;
        eawf_git::worktree::take_up(&self.tree)
            .map_err(|error| Unsaved::failed(&error).with(&self.saved))
    }
}

/// The `git diff` that makes the patch, before the commit it is taken
/// against. It is pinned to the form `git apply` reads, whatever the
/// operator's `diff.*` and `color.*` settings ask for; [`eawf_git::closed()`]
/// pins the two settings that have no option.
const PATCH: [&str; 12] = [
    "diff",
    "--binary",
    "--no-color",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--unified=3",
    "--inter-hunk-context=0",
    "--no-renames",
    "--no-relative",
    "--ws-error-highlight=none",
    "--output-indicator-context= ",
    // It turns `diff.orderFile` off.
    "-O/dev/null",
];

/// How many paths one git call is given, well below every system's limit on
/// the length of a command line.
const NAMES_PER_CALL: usize = 200;

/// The file names in `listed`, which git printed with `-z`.
fn names(listed: &[u8]) -> BTreeSet<OsString> {
    listed
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(eawf_git::os_name)
        .collect()
}

/// Writes `bytes` to the new file `patch`, or when that exists to the first
/// free one of `<name>.2.patch`, `<name>.3.patch` and so on beside it.
///
/// Returns the file written.
///
/// # Errors
///
/// Returns [`Unsaved::Failed`] when the file cannot be made or written.
fn write_beside(patch: &Path, bytes: &[u8]) -> Result<PathBuf, Unsaved> {
    let mut file = patch.to_path_buf();
    let mut number = 1_u32;
    loop {
        let written = fs::File::create_new(&file).and_then(|mut made| made.write_all(bytes));
        match written {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                number += 1;
                file = patch.with_extension(format!("{number}.patch"));
            }
            Err(error) => {
                return Err(Unsaved::failed(&format!(
                    "cannot write {}: {error}",
                    file.display()
                )));
            }
        }
    }
}

/// Runs `git -C <dir> <args>`, closed as [`eawf_git::closed()`] says, for
/// at most `limit`, and returns its standard output.
///
/// # Errors
///
/// As [`unsaved`], and [`Unsaved::Failed`] with git's message when it exits
/// other than 0.
fn git(dir: &Path, args: &[&str], limit: Duration) -> Result<Vec<u8>, Unsaved> {
    succeeded(args, eawf_git::closed(dir, args, limit))
}

/// Returns the standard output of the git call of `args` that gave `output`.
///
/// # Errors
///
/// As [`unsaved`], and [`Unsaved::Failed`] with git's message when it exited
/// other than 0.
fn succeeded(
    args: &[&str],
    output: Result<std::process::Output, GitError>,
) -> Result<Vec<u8>, Unsaved> {
    let named = args.iter().find(|arg| !arg.starts_with('-'));
    let call = format!("git {}", named.copied().unwrap_or_default());
    let output = output.map_err(|error| unsaved(&call, error))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(Unsaved::failed(&format!(
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Says why the git call `call` that gave `error` left the worktree unsaved:
/// [`Unsaved::TimedOut`] when it ran past its limit and was killed. Its text
/// has the name of the call alone, as the arguments may be many paths.
fn unsaved(call: &str, error: GitError) -> Unsaved {
    match error {
        GitError::TimedOut {
            seconds,
            gone: true,
            ..
        } => Unsaved::TimedOut {
            call: call.to_owned(),
            seconds,
            work: Work::Worktree,
        },
        // No other git may work on the files while this one may.
        GitError::TimedOut {
            seconds,
            gone: false,
            ..
        } => Unsaved::failed(&format!(
            "{call} did not end within {seconds} s, and a program of it may still run"
        )),
        GitError::Spawn { .. }
        | GitError::Failed { .. }
        | GitError::Program { .. }
        | GitError::Nested { .. } => Unsaved::failed(&error),
    }
}

/// The trimmed text of a git call's output.
fn text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).trim().to_owned()
}

/// The current time, RFC 3339 in UTC to the second.
fn now_seconds() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    eawf_layout::civil::rfc3339_seconds(seconds)
}

const fn store_provider(provider: eawf_config::model::Provider) -> eawf_store::record::Provider {
    match provider {
        eawf_config::model::Provider::Claude => eawf_store::record::Provider::Claude,
        eawf_config::model::Provider::Codex => eawf_store::record::Provider::Codex,
    }
}

// The jail-off backend runs on Linux only, so the Runs these tests resume
// and dispatch do too.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use eawf_layout::Instance;
    use eawf_model::keys::{RunKey, TaskKey};
    use eawf_model::run::{RunBinding, RunRecord};
    use eawf_model::status::RunStatus;
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::log::NewRecord;
    use eawf_store::record::{
        Activity, BatchStepDone, BatchStepName, Body, CommittedRef, DispatchedRef, EntityCreated,
        EntityRow, ErrorSide, ObjectId, Provider, ReportedRef, RequestStamp, RunCheckpoint,
        RunError, RunKind, RunOpen, RunSession, RunStatusCause, RunStatusSet, Verdict,
    };
    use serde_json::{Value, json};

    use super::{RunMove, at_boot, recover, task_status};
    use crate::journal::{self, Continuation};
    use crate::ops::Call;
    use crate::repo_state::RepoState;
    use crate::worker::supervise::tests::{
        self as supervised, Fixture, SUBSCRIPTION, TASK, TestResult, scenario,
    };

    /// The Task of the fixture's second Task.
    const OTHER_TASK: &str = "ABC-0002";

    /// The session the fake worker names.
    const SESSION: &str = "fake-session";

    /// The fixture hub whose workers play `name`, under an instance of
    /// this test process alone: the user's systemd scopes are shared by
    /// every process of the user, and recovery stops a Run's scopes by
    /// instance and Run key, so a shared instance would let one test
    /// process stop the scopes of another.
    async fn fixture(name: &str) -> Result<Fixture, Box<dyn Error>> {
        fixture_with(name, |_| {}).await
    }

    /// As [`fixture`], with the workers `adjust` changed before the hub
    /// starts.
    async fn fixture_with(
        name: &str,
        adjust: impl FnOnce(&mut crate::worker::supervise::Workers),
    ) -> Result<Fixture, Box<dyn Error>> {
        static FIXTURES: AtomicU32 = AtomicU32::new(0);
        let instance = Instance::parse(&format!(
            "t{}-{}",
            std::process::id(),
            FIXTURES.fetch_add(1, Ordering::Relaxed)
        ))?;
        Fixture::with(scenario(name)?, SUBSCRIPTION, |workers| {
            workers.instance = instance;
            adjust(workers);
        })
        .await
    }

    /// A process in a transient user scope of its own, which the test
    /// stops however it ends.
    struct Survivor {
        child: std::process::Child,
        scope: String,
    }

    impl Drop for Survivor {
        fn drop(&mut self) {
            let _ = eawf_layout::process::command("systemctl")
                .args(["--user", "stop", &format!("{}.scope", self.scope)])
                .stdin(std::process::Stdio::null())
                .output();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The test's own git, with the repository's hooks and file system
    /// monitor off.
    fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = eawf_layout::process::command("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git {} failed: {stderr}", args.join(" ")).into());
        }
        Ok(super::text(&output.stdout))
    }

    async fn state(fixture: &Fixture) -> Result<Arc<RepoState>, Box<dyn Error>> {
        crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    async fn write(state: &RepoState, body: Body) -> TestResult {
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body,
            })?
            .await?;
        Ok(())
    }

    async fn status(
        state: &RepoState,
        run: &RunKey,
        status: RunStatus,
        cause: Option<RunStatusCause>,
    ) -> TestResult {
        let mut set = RunStatusSet::moved(run.clone(), status, None);
        set.cause = cause;
        write(state, Body::RunStatus(set)).await
    }

    /// Writes what a hub leaves of a Run of `task` it launched: created,
    /// opened and RUNNING.
    async fn launched(state: &RepoState, run: &str, task: &str) -> Result<RunKey, Box<dyn Error>> {
        let key: RunKey = run.parse()?;
        let task: TaskKey = task.parse()?;
        write(
            state,
            Body::EntityCreated(EntityCreated {
                request: RequestStamp::new(
                    "runtime.task.dispatch",
                    run,
                    &json!({"task": task.as_str()}),
                )?,
                entity: EntityRow::Run(RunRecord {
                    key: key.clone(),
                    binding: RunBinding::Task(task.clone()),
                    status: RunStatus::Queued,
                    exit_class: None,
                    salvaged: false,
                    retry_of: None,
                    interrupted_cause: None,
                    worktree_disposition: None,
                }),
            }),
        )
        .await?;
        write(
            state,
            Body::RunOpen(Box::new(RunOpen {
                run: key.clone(),
                kind: RunKind::Worker,
                provider: Provider::Claude,
                harness: None,
                session_ref: SESSION.to_owned(),
                task_key: Some(task),
                job_key: None,
                parent_run: None,
                retry_of: None,
                activity: Activity::Implement,
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })),
        )
        .await?;
        status(state, &key, RunStatus::Running, None).await?;
        Ok(key)
    }

    async fn session(state: &RepoState, run: &RunKey) -> TestResult {
        write(
            state,
            Body::RunSession(RunSession {
                run: run.clone(),
                provider_session: SESSION.to_owned(),
            }),
        )
        .await
    }

    /// Creates the Task `task` of the fixture's repository.
    async fn create_task(fixture: &Fixture, task: &str) -> TestResult {
        let urn = Urn::new(UrnTarget::Entity {
            workspace: "ABC".parse()?,
            project: "ABC".parse()?,
            repository: "ABC".parse()?,
            key: EntityKey::Task(task.parse()?),
        })?;
        let created = fixture
            .hub
            .dispatch
            .call(
                "domain.task.create",
                Call {
                    hub: Arc::clone(&fixture.hub),
                    params: json!({
                        "cwd": fixture.main,
                        "urn": urn.to_string(),
                        "expected_revision": 0,
                        "idempotency_key": format!("create-{task}"),
                        "actor": "operator:OP-0001",
                        "spec": {"key": task, "title": "Do more work", "intent": "More work."},
                    }),
                },
            )
            .await?;
        if created["status"] != "ok" {
            return Err(format!("the Task was not created: {created}").into());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_run_gets_no_second_known_limit_row() -> TestResult {
        use eawf_jail::windows::spawn::{JOB_PLAN, KnownLimit};

        let limit = KnownLimit::JobLimits {
            plan: JOB_PLAN,
            reason: "denied".to_owned(),
        };
        for written in [false, true] {
            let forced = limit.clone();
            let fixture = fixture_with("report", move |workers| {
                workers.forced_limit = Some(forced);
            })
            .await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            session(&state, &run).await?;
            if written {
                write(
                    &state,
                    Body::RunError(RunError {
                        run: run.clone(),
                        code: "known_limit".to_owned(),
                        class: ErrorSide::Hub,
                        message: limit.message(),
                        diagnostic_ref: None,
                    }),
                )
                .await?;
            }
            kill(&fixture, state).await?;

            at_boot(&fixture.hub).await;

            let resumed = fixture.ended(run.as_str()).await?;
            assert_eq!(resumed["status"], "COMPLETED", "{resumed}");
            let rows = fixture.of("run.error", run.as_str())?;
            let limits = rows.iter().filter(|row| row["code"] == "known_limit");
            assert_eq!(
                limits.count(),
                1,
                "row before the restart {written}: {rows:?}"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runs_of_the_last_hub_are_decided_after_the_jail_check() -> TestResult {
        for found in [RunStatus::Interrupted, RunStatus::Queued, RunStatus::Failed] {
            decided_after_the_jail_check(found).await?;
        }
        Ok(())
    }

    /// Checks that the jail is probed once at the boot that finds one Run,
    /// interrupted, still queued or owed its retry, as `found` says.
    async fn decided_after_the_jail_check(found: RunStatus) -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use eawf_jail::windows::probe::WorkFolder;

        let probes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        let present = std::env::current_exe()?;
        let fixture = fixture_with("report", move |workers| {
            workers.confinement = eawf_jail::Confinement::Jail;
            workers.bwrap = present;
            workers.containment = crate::worker::supervise::Containment::probing(Arc::new(
                move |_: &Path, _: &WorkFolder| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ));
        })
        .await?;
        let state = state(&fixture).await?;
        let run = if found == RunStatus::Queued {
            queued(&state, "RUN-00000001", TASK, None).await?
        } else {
            launched(&state, "RUN-00000001", TASK).await?
        };
        if found == RunStatus::Interrupted {
            session(&state, &run).await?;
        } else if found == RunStatus::Failed {
            failed(&state, &run, eawf_model::run::RunExitClass::Crash).await?;
        }
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(probes.load(Ordering::SeqCst), 1, "{found:?}");
        // The program in place of bwrap is none: the Run started and failed.
        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        Ok(())
    }

    /// Writes the QUEUED Run `run` of `task`, a retry of `retry_of` when
    /// given, as a dispatch does before its admission.
    async fn queued(
        state: &RepoState,
        run: &str,
        task: &str,
        retry_of: Option<&RunKey>,
    ) -> Result<RunKey, Box<dyn Error>> {
        let key: RunKey = run.parse()?;
        write(
            state,
            Body::EntityCreated(EntityCreated {
                request: RequestStamp::new("runtime.task.dispatch", run, &json!({"task": task}))?,
                entity: EntityRow::Run(RunRecord {
                    key: key.clone(),
                    binding: RunBinding::Task(task.parse()?),
                    status: RunStatus::Queued,
                    exit_class: None,
                    salvaged: false,
                    retry_of: retry_of.cloned(),
                    interrupted_cause: None,
                    worktree_disposition: None,
                }),
            }),
        )
        .await?;
        Ok(key)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_a_queued_run_that_is_not_in_the_queue_ends_it_once() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        let cancel = || fixture.control(run.as_str(), json!({"control": "cancel"}), "cancel");

        // Both requests wait on the guard, so neither sees the other's record
        // before it looks for the Run.
        let held = state.mutating().await;
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(held);
        };
        let (first, second, ()) = tokio::join!(cancel(), cancel(), release);

        let (first, second) = (first?, second?);
        assert_eq!(first["status"], "CANCELLED", "{first}");
        assert_eq!(second["status"], "CANCELLED", "{second}");
        assert_ne!(first["replayed"], second["replayed"]);
        assert_eq!(fixture.of("run.status", run.as_str())?.len(), 1);
        Ok(())
    }

    /// Writes `run.open` of the Run `run` of `task`.
    async fn open(state: &RepoState, run: &RunKey, task: &str) -> TestResult {
        write(
            state,
            Body::RunOpen(Box::new(RunOpen {
                run: run.clone(),
                kind: RunKind::Worker,
                provider: Provider::Claude,
                harness: None,
                session_ref: SESSION.to_owned(),
                task_key: Some(task.parse()?),
                job_key: None,
                parent_run: None,
                retry_of: None,
                activity: Activity::Implement,
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })),
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_requeues_queued_runs() -> TestResult {
        // The only Run never started, so no run segment exists yet.
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        assert_eq!(fixture.of("run.open", run.as_str())?.len(), 1);
        let created: Vec<Value> = of_kind(&fixture, "entity.created")?
            .into_iter()
            .filter(|record| record["data"].to_string().contains("RUN-"))
            .collect();
        assert_eq!(created.len(), 1, "{created:?}");
        assert!(of_kind(&fixture, "notice")?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_requeues_queued_runs_that_opened_with_no_second_opening() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        open(&state, &run, TASK).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        assert_eq!(fixture.of("run.open", run.as_str())?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_requeues_queued_runs_that_retry_as_the_last_retry() -> TestResult {
        let fixture = fixture("crash").await?;
        let state = state(&fixture).await?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        let mut set = RunStatusSet::moved(first.clone(), RunStatus::Failed, None);
        set.exit_class = Some(eawf_model::run::RunExitClass::Oom);
        write(&state, Body::RunStatus(set)).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(fixture.ended(retry.as_str()).await?["status"], "FAILED");
        let opened = fixture.of("run.open", retry.as_str())?;
        assert_eq!(opened[0]["retry_of"], first.as_str(), "{opened:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let notices = loop {
            let notices = of_kind(&fixture, "notice")?;
            if !notices.is_empty() {
                break notices;
            }
            assert!(std::time::Instant::now() < deadline, "no notice came");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        assert_eq!(notices[0]["data"]["code"], "infrastructure_twice");
        let text = notices[0]["data"]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("RUN-00000001 ended by oom and its retry RUN-00000002 by crash"),
            "{text}"
        );
        assert_eq!(of_kind(&fixture, "run.launch")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_removes_the_run_home_of_a_failed_run() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let home = fixture.run_home(run.as_str());
        fs::create_dir_all(home.join("home"))?;
        fs::write(home.join("home").join("left.txt"), "left\n")?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "hub_restart", "{ended}");
        assert!(!home.exists(), "the Run home stays after its Run ended");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_branch_is_recorded_so_a_restart_works_on_it_whatever_main_has_checked_out()
    -> TestResult {
        for (resumes, switch) in [
            (true, &["checkout", "--quiet", "--detach"][..]),
            (false, &["checkout", "--quiet", "--detach"]),
            (true, &["checkout", "--quiet", "-b", "elsewhere", "HEAD~1"]),
            (false, &["checkout", "--quiet", "-b", "elsewhere", "HEAD~1"]),
        ] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            git(
                &fixture.main,
                &[
                    "-c",
                    "user.name=eawf fixture",
                    "-c",
                    "user.email=",
                    "commit",
                    "--quiet",
                    "--allow-empty",
                    "-m",
                    "base",
                ],
            )?;
            let base = git(&fixture.main, &["rev-parse", "HEAD"])?;
            let path = state.repo().worktree(&TASK.to_lowercase());
            let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            if resumes {
                session(&state, &run).await?;
            }
            git(&fixture.main, switch)?;
            kill(&fixture, state).await?;

            at_boot(&fixture.hub).await;

            let last = if resumes {
                "RUN-00000001"
            } else {
                "RUN-00000002"
            };
            let ended = fixture.ended(last).await?;
            assert_eq!(
                ended["status"], "COMPLETED",
                "{resumes} {switch:?}: {ended}"
            );
            let head = git(&path, &["symbolic-ref", "--short", "HEAD"])?;
            assert_eq!(head, tree.branch, "{resumes} {switch:?}");
            // Fails unless the Task branch still holds its base.
            git(&path, &["merge-base", "--is-ancestor", &base, "HEAD"])?;
        }
        Ok(())
    }

    /// Writes that the plan login of Claude is paused until `until`.
    async fn paused(
        state: &RepoState,
        until: Option<std::time::SystemTime>,
        cause: eawf_store::record::PauseCause,
    ) -> TestResult {
        let until = until
            .map(|until| -> Result<_, Box<dyn Error>> {
                let since = until.duration_since(std::time::UNIX_EPOCH)?;
                let text =
                    eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis());
                Ok(eawf_store::record::UtcMillis::try_from(text)?)
            })
            .transpose()?;
        write(
            state,
            Body::LoginPaused(eawf_store::record::LoginPaused {
                provider: Provider::Claude,
                auth: eawf_store::record::LoginAuth::Subscription,
                until,
                cause,
            }),
        )
        .await
    }

    /// Whether the hub holds admission on the plan login of Claude.
    fn holds(fixture: &Fixture) -> bool {
        fixture.hub.scheduler.logins.paused(
            eawf_config::model::Provider::Claude,
            eawf_store::record::LoginAuth::Subscription,
        )
    }

    /// Waits until the pause of the plan login ended.
    async fn resumes(fixture: &Fixture) -> TestResult {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while holds(fixture) {
            assert!(std::time::Instant::now() < deadline, "the pause holds on");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_restores_login_pauses_until_the_last_one_ends() -> TestResult {
        use eawf_store::record::PauseCause;
        use std::time::{Duration, SystemTime};

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let until = SystemTime::now() + Duration::from_millis(2500);
        // The last record holds, not the one that ends last.
        let hour = SystemTime::now() + Duration::from_secs(3600);
        paused(&state, Some(hour), PauseCause::RateLimited).await?;
        paused(&state, Some(until), PauseCause::RateLimited).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert!(holds(&fixture));
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        assert!(SystemTime::now() >= until, "the Run started in the pause");
        assert!(!holds(&fixture));
        assert_eq!(of_kind(&fixture, "login.paused")?.len(), 2);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_restores_login_pauses_only_until_their_end() -> TestResult {
        use eawf_store::record::PauseCause;
        use std::time::{Duration, SystemTime};

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let past = SystemTime::now() - Duration::from_millis(1);
        paused(&state, Some(past), PauseCause::RateLimited).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert!(!holds(&fixture));
        Ok(())
    }

    /// Seals every question of the first question set of `state`.
    async fn answer(state: &RepoState) -> TestResult {
        let mut opened = state
            .read(|index| index.question_sets().values().next().cloned())
            .ok_or("no question set")?;
        for question in &mut opened.questions {
            question.status = eawf_model::question::QuestionStatus::Sealed;
        }
        opened.request = RequestStamp::new("question.answer", "test-answer", &json!({}))?;
        write(state, Body::QuestionSet(Box::new(opened))).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_restores_login_pauses_while_their_question_is_open() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        crate::worker::login::raise(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        paused(&state, None, eawf_store::record::PauseCause::LoginExpired).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert!(holds(&fixture));
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        let reopened = self::state(&fixture).await?;
        answer(&reopened).await?;
        resumes(&fixture).await?;
        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_restores_login_pauses_only_while_a_question_waits() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        crate::worker::login::raise(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        paused(&state, None, eawf_store::record::PauseCause::LoginExpired).await?;
        answer(&state).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert!(!holds(&fixture));
        Ok(())
    }

    /// Stops the repository's writer as a killed hub leaves it: whatever
    /// it wrote stays, nothing more is written.
    async fn kill(fixture: &Fixture, state: Arc<RepoState>) -> TestResult {
        drop(state);
        let closed = fixture
            .hub
            .repos
            .close(&"ABC".parse()?)
            .await
            .map_err(|error| error.to_string())?;
        drop(closed);
        Ok(())
    }

    fn statuses(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        fixture.of("run.status", run)
    }

    fn of_kind(fixture: &Fixture, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        Ok(fixture
            .records()?
            .into_iter()
            .filter(|record| record["kind"] == kind)
            .collect())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kill_resumes_session_and_redispatches_sessionless() -> TestResult {
        let fixture = fixture("report").await?;
        create_task(&fixture, OTHER_TASK).await?;
        let state = state(&fixture).await?;
        let with_session = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &with_session).await?;
        let sessionless = launched(&state, "RUN-00000002", OTHER_TASK).await?;
        let tree = eawf_git::worktree::ensure(
            &fixture.main,
            &state.repo().worktree("abc-0002"),
            &OTHER_TASK.parse()?,
        )?;
        fs::write(tree.path.join("untracked.txt"), "new work\n")?;
        fs::write(tree.path.join(".gitignore"), "edited\n")?;
        // Saving this file keeps the second Run's decision busy well past
        // the time the first Run, handed to the scheduler, needs to be
        // admitted, so an admission before the last decision shows here.
        fs::write(tree.path.join("bulk.bin"), incompressible(BULK_BYTES))?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        let resumed = fixture.ended("RUN-00000001").await?;
        assert_eq!(resumed["status"], "COMPLETED", "{resumed}");
        let moves = statuses(&fixture, "RUN-00000001")?;
        assert_eq!(moves[1]["status"], "INTERRUPTED", "{moves:?}");
        assert_eq!(moves[1]["cause"], "hub_restart", "{moves:?}");
        assert_eq!(moves[2]["status"], "RUNNING", "{moves:?}");
        assert_eq!(moves[2]["cause"], "resume", "{moves:?}");
        assert_eq!(moves[2]["worktree_disposition"], "keep", "{moves:?}");
        assert_eq!(
            fixture.of("run.open", "RUN-00000001")?.len(),
            1,
            "a resumed Run keeps its key and opens once"
        );

        let moves = statuses(&fixture, sessionless.as_str())?;
        assert_eq!(moves[1]["cause"], "hub_restart", "{moves:?}");
        assert_eq!(moves[2]["status"], "FAILED", "{moves:?}");
        assert_eq!(moves[2]["exit_class"], "hub_restart", "{moves:?}");
        assert_eq!(moves[2]["worktree_disposition"], "reset_saved", "{moves:?}");
        let patch = fs::read_to_string(state_patch(&fixture.main, "RUN-00000002"))?;
        assert!(patch.contains("untracked.txt"), "{patch}");
        assert!(patch.contains("+new work"), "{patch}");
        assert!(patch.contains("+edited"), "{patch}");
        assert!(
            !tree.path.join("untracked.txt").exists(),
            "the worktree is reset"
        );
        assert_ne!(
            fs::read_to_string(tree.path.join(".gitignore"))?,
            "edited\n"
        );

        let again = fixture
            .records()?
            .into_iter()
            .find(|record| {
                record["kind"] == "run.open" && record["data"]["retry_of"] == "RUN-00000002"
            })
            .ok_or("the sessionless Run's Task was not dispatched again")?;
        let again = again["data"]["run"]
            .as_str()
            .ok_or("no Run key")?
            .to_owned();
        assert_eq!(fixture.ended(&again).await?["status"], "COMPLETED");

        let notices = of_kind(&fixture, "notice")?;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0]["data"]["code"], "hub_restarted");
        let text = notices[0]["data"]["text"].as_str().unwrap_or_default();
        assert!(
            text.ends_with("resumed 1 Runs, dispatched 1 again, 1 worktrees reset (patches kept)"),
            "{text}"
        );

        // Recovery decides every Run before any is admitted again.
        let seq = |record: &Value| record["seq"].as_u64().unwrap_or(u64::MAX);
        let run_records = fixture.records()?;
        let last_decision = run_records
            .iter()
            .filter(|record| {
                record["kind"] == "run.status"
                    && ["INTERRUPTED", "FAILED"]
                        .contains(&record["data"]["status"].as_str().unwrap_or(""))
            })
            .map(seq)
            .max()
            .ok_or("no decision")?;
        let first_admission = run_records
            .iter()
            .filter(|record| record["kind"] == "run.phase" && record["data"]["phase"] == "admitted")
            .map(seq)
            .min()
            .ok_or("no admission")?;
        assert!(
            last_decision < first_admission,
            "{last_decision} {first_admission}"
        );
        Ok(())
    }

    /// The size of the untracked file that slows a worktree's save.
    const BULK_BYTES: usize = 8 << 20;

    /// `len` bytes git cannot compress, from a fixed xorshift sequence.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut word: u64 = 0x9e37_79b9_7f4a_7c15;
        (0..len)
            .map(|_| {
                word ^= word << 13;
                word ^= word >> 7;
                word ^= word << 17;
                word.to_le_bytes()[0]
            })
            .collect()
    }

    fn state_patch(main: &Path, run: &str) -> std::path::PathBuf {
        crate::worker::supervise::tests::repo_at(main)
            .runtime_path(eawf_layout::RuntimeKind::Recovery)
            .join(format!("{run}.patch"))
    }

    /// Journals the steps of `run` for the Task of BAT-0001 up to the commit
    /// `sha` of `tree`.
    async fn journal_commit(state: &RepoState, run: &RunKey, sha: &str, tree: &str) -> TestResult {
        for step in [
            BatchStepDone::Dispatched(DispatchedRef {
                provider_session: SESSION.to_owned(),
                head: None,
            }),
            BatchStepDone::Reported(ReportedRef {
                verdict: Verdict::Pass,
            }),
            BatchStepDone::Committed(CommittedRef {
                sha: ObjectId::try_from(sha.to_owned())?,
                tree: ObjectId::try_from(tree.to_owned())?,
            }),
        ] {
            journal::append(
                state,
                "BAT-0001".parse()?,
                Some(TASK.parse()?),
                Some(run.clone()),
                step,
            )
            .await?;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_before_gated_reruns_gates_only() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        status(&state, &run, RunStatus::Completed, None).await?;
        let batch: eawf_model::keys::BatchKey = "BAT-0001".parse()?;
        let task: TaskKey = TASK.parse()?;
        let sha = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let tree = git(&fixture.main, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &tree).await?;
        kill(&fixture, state).await?;
        let steps_before = of_kind(&fixture, "batch.step")?.len();

        let state = self::state(&fixture).await?;
        let recovered = recover(&fixture.hub, &state).await?;

        assert_eq!(
            recovered.continuations,
            vec![Continuation {
                batch,
                task: Some(task),
                run: Some(run),
                next: BatchStepName::Gated,
            }]
        );
        assert!(recovered.marked.is_empty() && recovered.resumed.is_empty());
        assert!(recovered.dispatched.is_empty() && recovered.reset.is_empty());
        assert_eq!(
            of_kind(&fixture, "run.open")?.len(),
            1,
            "no Run is dispatched again"
        );
        assert_eq!(
            of_kind(&fixture, "batch.step")?.len(),
            steps_before,
            "no step before the gates is repeated"
        );
        assert!(of_kind(&fixture, "notice")?.is_empty());
        Ok(())
    }

    /// Files a plan that holds the fixture's Task in BAT-0001 with `status`.
    async fn plan_task(fixture: &Fixture, status: &str) -> TestResult {
        let mut task = supervised::planned(TASK, &["src"]);
        task["status"] = json!(status);
        supervised::plan(fixture, &[task]).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_claim_the_task_of_a_queued_run_the_last_hub_did_not() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "PLANNED").await?;
        let state = state(&fixture).await?;
        queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
        supervised::moved_through(&fixture, TASK, &moves).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_claim_the_task_of_a_queued_run_that_cannot_start_yet() -> TestResult
    {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "PLANNED").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;
        // Without a login the Run stays QUEUED, so no start claims the Task.
        fs::remove_file(&fixture.hub.workers.claude_token)?;

        boots(&fixture).await?;

        assert!(statuses(&fixture, run.as_str())?.is_empty(), "it waits");
        assert_eq!(supervised::statuses(&fixture, TASK)?, ["CLAIMED"]);
        Ok(())
    }

    /// A Run made by hand had no guard checked, so recovery checks them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_guards_hold_a_run_made_by_hand_after_a_restart() -> TestResult {
        for (dependency, starts) in [("PLANNED", false), ("COMPLETED", true)] {
            let fixture = fixture("report").await?;
            let mut task = supervised::planned(TASK, &["src"]);
            task["depends_on"] = json!(["ABC-0002"]);
            let mut other = supervised::planned("ABC-0002", &["docs"]);
            other["status"] = json!(dependency);
            supervised::plan(&fixture, &[task, other]).await?;
            let run = "RUN-00000001";
            let urn = ["eawf", "://ABC/run/", run].concat();
            let made = fixture
                .call(
                    "domain.run.create",
                    json!({
                        "urn": urn,
                        "expected_revision": 0,
                        "idempotency_key": "by-hand",
                        "actor": "operator:OP-0001",
                        "spec": {"key": run, "task_key": TASK},
                    }),
                )
                .await?;
            assert_eq!(made["status"], "ok", "{made}");
            kill(&fixture, state(&fixture).await?).await?;

            boots(&fixture).await?;

            let ended = fixture.ended(run).await?;
            if starts {
                assert_eq!(ended["status"], "COMPLETED", "{ended}");
                let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
                supervised::moved_through(&fixture, TASK, &moves).await?;
            } else {
                let moved = supervised::statuses(&fixture, TASK)?;
                assert_eq!(ended["status"], "CANCELLED", "{ended}");
                assert!(moved.is_empty(), "{moved:?}");
                assert!(fixture.of("run.launch", run)?.is_empty(), "it started");
                let errors = fixture.of("run.error", run)?;
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0]["code"], "transition_guard_failed");
                let message = errors[0]["message"].as_str().unwrap_or_default();
                for named in ["dependencies_completed", "ABC-0002 is PLANNED"] {
                    assert!(message.contains(named), "{message}");
                }
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_wait_for_the_last_live_run_of_the_task() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let first = queued(&state, "RUN-00000001", TASK, None).await?;
        let second = queued(&state, "RUN-00000002", TASK, None).await?;
        let alone = state.mutating().await;

        status(&state, &first, RunStatus::Cancelled, None).await?;
        task_status::follow(&state, &alone, &first, RunMove::Cancelled).await?;
        assert!(supervised::statuses(&fixture, TASK)?.is_empty());

        status(&state, &second, RunStatus::Cancelled, None).await?;
        task_status::follow(&state, &alone, &second, RunMove::Cancelled).await?;
        assert_eq!(supervised::statuses(&fixture, TASK)?, ["PLANNED"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_fail_a_task_whose_worktree_was_not_saved() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let base = leave_the_base(&fixture.main)?;
        fs::write(fixture.main.join(".git").join(base), "junk\n")?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
        assert_eq!(supervised::statuses(&fixture, TASK)?, ["FAILED"]);
        Ok(())
    }

    /// The last hub stopped between the Run's move to RUNNING and its Task's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_start_the_task_of_a_resumed_run() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "CLAIMED").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        supervised::moved_through(&fixture, TASK, &["RUNNING", "READY_TO_INTEGRATE"]).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_ignore_the_end_of_a_reviewer_run() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let author = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &author, RunStatus::Completed, None).await?;
        let reviewer = reviewing(&state, "RUN-00000002", "RUN-00000001").await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        not_taken_up(&fixture, &reviewer, "CANCELLED")?;
        assert!(supervised::statuses(&fixture, TASK)?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_fail_a_task_whose_retry_cannot_be_written_at_boot() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        // No Run key follows this one.
        let run = launched(&state, "RUN-99999999", TASK).await?;
        failed(&state, &run, super::RunExitClass::Crash).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(supervised::statuses(&fixture, TASK)?, ["FAILED"]);
        let text = one_notice(&fixture, "retry_not_written").await?;
        assert!(
            text.ends_with(
                "; ABC-0001 is FAILED, and no command of this version moves a FAILED Task"
            ),
            "{text}"
        );
        Ok(())
    }

    /// The hub stopped after the Run failed, then a plan took up its Task. The
    /// notice is filed once, however often the hub starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_guards_leave_no_retry_beside_a_plan_that_holds_the_task() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let home = fixture.run_home(run.as_str());
        fs::create_dir_all(&home)?;
        failed(&state, &run, super::RunExitClass::Crash).await?;
        supervised::promote(&fixture).await?;
        kill(&fixture, state).await?;

        for _ in 0..2 {
            boots(&fixture).await?;

            let text = one_notice(&fixture, "retry_not_written").await?;
            assert_eq!(text, supervised::HELD_BY_THE_PLAN);
            assert!(retries(&fixture, &run)?.is_empty());
            assert!(supervised::statuses(&fixture, TASK)?.is_empty());
            assert!(!home.exists(), "its home goes");
            kill(&fixture, self::state(&fixture).await?).await?;
        }
        Ok(())
    }

    /// The next Run of the Task clears the notice, dispatched or made by hand.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_next_run_of_a_task_clears_the_notice_of_its_missing_retry() -> TestResult {
        for by_hand in [false, true] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let first = launched(&state, "RUN-00000001", TASK).await?;
            failed(&state, &first, super::RunExitClass::Crash).await?;
            plan_task(&fixture, "PLANNED").await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;
            one_notice(&fixture, "retry_not_written").await?;

            if by_hand {
                let state = self::state(&fixture).await?;
                queued(&state, "RUN-00000002", TASK, None).await?;
                kill(&fixture, state).await?;
                boots(&fixture).await?;
            } else {
                assert_eq!(fixture.run().await?, "RUN-00000002");
            }

            assert_eq!(fixture.ended("RUN-00000002").await?["status"], "COMPLETED");
            let mut notices = of_kind(&fixture, "notice")?;
            notices.retain(|notice| notice["data"]["code"] == "retry_not_written");
            assert_eq!(notices.len(), 2, "{by_hand}: {notices:?}");
            assert_eq!(notices[1]["data"]["cleared"], true, "{by_hand}");
            assert_eq!(notices[1]["data"]["key"], notices[0]["data"]["key"]);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_start_a_queued_run_whose_task_is_claimed() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "CLAIMED").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        supervised::moved_through(&fixture, TASK, &["RUNNING", "READY_TO_INTEGRATE"]).await
    }

    /// A retry made by hand works for the Batch its Task has by then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_follow_a_retry_made_by_hand_after_the_plan() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &first, super::RunExitClass::Crash).await?;
        plan_task(&fixture, "PLANNED").await?;
        queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
        supervised::moved_through(&fixture, TASK, &moves).await
    }

    /// No guard was checked for a queued Run of a Task that is not at work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_guards_hold_a_queued_run_as_they_would_its_dispatch() -> TestResult {
        for (found, guard) in [("demoted", Some("task_planned")), ("in no Batch", None)] {
            let fixture = fixture("report").await?;
            if found == "demoted" {
                plan_task(&fixture, "DRAFT").await?;
            }
            let state = state(&fixture).await?;
            let run = queued(&state, "RUN-00000001", TASK, None).await?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let ended = fixture.ended(run.as_str()).await?;
            let errors = fixture.of("run.error", run.as_str())?;
            if let Some(guard) = guard {
                assert_eq!(ended["status"], "CANCELLED", "{found}: {ended}");
                assert_eq!(errors.len(), 1, "{found}: {errors:?}");
                assert_eq!(errors[0]["code"], "transition_guard_failed");
                let message = errors[0]["message"].as_str().unwrap_or_default();
                assert!(message.contains(guard), "{found}: {message}");
            } else {
                assert_eq!(ended["status"], "COMPLETED", "{found}: {ended}");
                assert!(errors.is_empty(), "{found}: {errors:?}");
            }
            assert!(supervised::statuses(&fixture, TASK)?.is_empty(), "{found}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_try_a_claim_that_was_not_written_at_the_next_start() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "PLANNED").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        let log = state
            .repo()
            .runtime_path(eawf_layout::RuntimeKind::Log)
            .join("state.jsonl");
        kill(&fixture, state).await?;
        let writable = fs::metadata(&log)?.permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&log, read_only)?;

        boots(&fixture).await?;

        let text = one_notice(&fixture, "admission_waiting").await?;
        assert!(
            text.starts_with("RUN-00000001 stays queued: its Task was not claimed: "),
            "{text}"
        );
        let mut live = fixture.hub.workers.live_runs();
        live.wait_for(|live| *live == 0).await?;
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        assert!(statuses(&fixture, run.as_str())?.is_empty(), "it is QUEUED");
        assert!(supervised::statuses(&fixture, TASK)?.is_empty());

        fs::set_permissions(&log, writable)?;
        let state = self::state(&fixture).await?;
        kill(&fixture, state).await?;
        boots(&fixture).await?;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
        supervised::moved_through(&fixture, TASK, &moves).await?;
        assert_eq!(fixture.of("run.open", run.as_str())?.len(), 1);
        assert!(retries(&fixture, &run)?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_status_moves_fail_a_task_only_with_its_interrupted_retry() -> TestResult {
        for is_retry in [false, true] {
            let fixture = fixture("sleep").await?;
            plan_task(&fixture, "RUNNING").await?;
            let state = state(&fixture).await?;
            let first = launched(&state, "RUN-00000001", TASK).await?;
            if is_retry {
                let mut set = RunStatusSet::moved(first.clone(), RunStatus::Failed, None);
                set.exit_class = Some(super::RunExitClass::Crash);
                write(&state, Body::RunStatus(set)).await?;
                let retry = queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
                open(&state, &retry, TASK).await?;
                status(&state, &retry, RunStatus::Running, None).await?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let last = if is_retry {
                "RUN-00000002"
            } else {
                "RUN-00000001"
            };
            assert_eq!(fixture.ended(last).await?["status"], "FAILED");
            if is_retry {
                supervised::moved_through(&fixture, TASK, &["FAILED"]).await?;
            } else {
                fixture
                    .wait_for("run.status", "RUN-00000002", |data| {
                        data["status"] == "RUNNING"
                    })
                    .await?;
                assert!(supervised::statuses(&fixture, TASK)?.is_empty());
            }
        }
        Ok(())
    }

    /// A Run that pointed its worktree's HEAD at the main checkout's branch
    /// before the hub stopped leaves that branch where it was: recovery
    /// runs no git on the worktree and ends the Run as redirected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_restart_leaves_main_where_it_was_when_the_worktree_head_names_it() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let tree = eawf_git::worktree::ensure(
            &fixture.main,
            &state.repo().worktree("abc-0001"),
            &TASK.parse()?,
        )?;
        fs::write(tree.path.join("work.txt"), "task work\n")?;
        git(&tree.path, &["add", "work.txt"])?;
        git(
            &tree.path,
            &[
                "-c",
                "user.name=eawf fixture",
                "-c",
                "user.email=",
                "commit",
                "--quiet",
                "-m",
                "task work",
            ],
        )?;
        let sha = git(&tree.path, &["rev-parse", "HEAD"])?;
        let committed_tree = git(&tree.path, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &committed_tree).await?;
        let main_branch = git(&fixture.main, &["symbolic-ref", "HEAD"])?;
        let before = git(&fixture.main, &["rev-parse", &main_branch])?;
        let head = tree.git_dir.join("HEAD");
        fs::write(&head, format!("ref: {main_branch}\n"))?;
        fs::write(tree.path.join("unsaved.txt"), "unsaved\n")?;
        let home = fixture.run_home(run.as_str());
        fs::create_dir_all(home.join("home"))?;
        kill(&fixture, state).await?;

        let state = self::state(&fixture).await?;
        let recovered = recover(&fixture.hub, &state).await?;

        assert!(!home.exists(), "the Run home stays after its Run ended");

        assert_eq!(
            git(&fixture.main, &["rev-parse", &main_branch])?,
            before,
            "the main checkout's branch moved"
        );
        assert!(recovered.reset.is_empty() && recovered.dispatched.is_empty());
        assert!(
            tree.path.join("unsaved.txt").is_file(),
            "the worktree was touched"
        );
        let moves = statuses(&fixture, run.as_str())?;
        let ended = moves.last().ok_or("no status")?;
        assert_eq!(ended["status"], "FAILED", "{moves:?}");
        assert_eq!(ended["exit_class"], "hub_restart", "{moves:?}");
        assert_eq!(ended["worktree_disposition"], "keep", "{moves:?}");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "worktree_redirected");
        let message = errors[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&head.display().to_string()), "{message}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_checkpoint_resumes_without_hub_restart() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        write(
            &state,
            Body::RunCheckpoint(RunCheckpoint {
                run: run.clone(),
                provider_session: SESSION.to_owned(),
                last_turn: "turn-1".to_owned(),
                worktree_head: None,
                dirty: false,
            }),
        )
        .await?;
        status(
            &state,
            &run,
            RunStatus::Interrupted,
            Some(RunStatusCause::Drain),
        )
        .await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        let moves = statuses(&fixture, run.as_str())?;
        assert!(
            moves.iter().all(|set| set["cause"] != "hub_restart"),
            "{moves:?}"
        );
        assert_eq!(moves[1]["status"], "INTERRUPTED", "{moves:?}");
        assert_eq!(moves[1]["cause"], "drain", "{moves:?}");
        assert_eq!(moves[2]["status"], "RUNNING", "{moves:?}");
        assert_eq!(moves[2]["cause"], "resume", "{moves:?}");
        assert_eq!(moves[2]["worktree_disposition"], "keep", "{moves:?}");
        assert!(
            of_kind(&fixture, "notice")?.is_empty(),
            "a drain files no notice"
        );
        assert!(
            of_kind(&fixture, "run.open")?
                .iter()
                .all(|open| open["data"]["retry_of"].is_null()),
            "a drained Run is not dispatched again"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kill_reaps_a_scope_that_outlived_its_hub() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let instance = &fixture.hub.workers.instance;
        let scope = eawf_jail::scope_unit(instance, state.project(), &run, 1);
        let mut survivor = survivor(&scope).await?;
        // Another project may hold the whole name of this Run in its code.
        let other = eawf_jail::scope_unit(instance, &"ABC-RUN-00000001".parse()?, &run, 1);
        let mut unrelated = self::survivor(&other).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        let exited = survivor.child.try_wait()?;
        assert!(exited.is_some(), "the scope's process outlived recovery");
        assert!(!scope_active(&scope)?, "the scope {scope} is still loaded");
        assert!(unrelated.child.try_wait()?.is_none(), "{other} was stopped");
        fixture.ended(run.as_str()).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_reaps_a_scope_with_no_project_in_its_name() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let instance = &fixture.hub.workers.instance;
        // The launch part is the nanoseconds since 1970, as in a real name.
        let launch = 1_700_000_000_000_000_001;
        let scope = format!("eawf-{}-{run}-{launch}", instance.as_str());
        let mut survivor = survivor(&scope).await?;
        // The longest code that starts as the Run's old name goes on.
        let other = eawf_jail::scope_unit(instance, &"RUN-00000001-123".parse()?, &run, launch);
        let mut unrelated = self::survivor(&other).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        let exited = survivor.child.try_wait()?;
        assert!(exited.is_some(), "the scope's process outlived recovery");
        assert!(!scope_active(&scope)?, "the scope {scope} is still loaded");
        assert!(unrelated.child.try_wait()?.is_none(), "{other} was stopped");
        fixture.ended(run.as_str()).await?;
        Ok(())
    }

    /// A Run is gone only when neither name of its scope is left.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_is_known_to_be_gone_once_both_its_scopes_are() -> TestResult {
        let fixture = fixture("report").await?;
        let instance = &fixture.hub.workers.instance;
        let (project, run) = ("ABC".parse()?, "RUN-00000001".parse()?);
        let launch = 1_700_000_000_000_000_002;
        let named = eawf_jail::scope_unit(instance, &project, &run, launch);
        let unnamed = format!("eawf-{}-{run}-{launch}", instance.as_str());
        let _survivors = [survivor(&named).await?, survivor(&unnamed).await?];

        assert!(super::reap(instance, &project, &run).await);

        assert!(!scope_active(&named)?, "{named} is left");
        assert!(!scope_active(&unnamed)?, "{unnamed} is left");
        Ok(())
    }

    /// A stop that failed says nothing about the scopes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_stop_leaves_the_run_in_doubt() -> TestResult {
        let run = "RUN-00000001".parse()?;
        for (program, gone) in [("true", true), ("false", false), ("no-such-program", false)] {
            let stopped = eawf_layout::process::command(program)
                .stdin(std::process::Stdio::null())
                .output();
            assert_eq!(super::is_gone(&run, stopped), gone, "{program}");
        }
        Ok(())
    }

    /// The git of a hub that was killed works on, and what it still writes
    /// would replace what a retry wrote.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_a_git_of_an_earlier_hub_works_on_is_left_alone() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let object = stepped.slow_files(&fixture.main)?;
        let earlier = {
            let (tree, base) = (stepped.tree.path.clone(), stepped.base.clone());
            std::thread::spawn(move || {
                let args = ["read-tree", "--reset", "-u", base.as_str()];
                eawf_git::closed(&tree, &args, std::time::Duration::from_secs(120))
            })
        };
        // It is written just before the object is read, which never ends.
        let written = stepped.tree.path.join("gone.txt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !written.exists() {
            assert!(std::time::Instant::now() < deadline, "no reset began");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // It is the reset of a hub that was killed after it saved the work.
        let patch = state
            .repo()
            .runtime(eawf_layout::RuntimeKind::Recovery)?
            .join("RUN-00000001.patch");
        fs::write(&patch, "the work\n")?;
        stepped.interrupted(&fixture, state, &run).await?;

        boots(&fixture).await?;

        assert!(
            stepped.tree.git_dir.join("index.lock").exists(),
            "its lock stays"
        );
        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "worktree_not_saved");
        let message = errors[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains("an earlier hub"), "{message}");
        let named = format!(
            "the state of the worktree is not known, and the Run's uncommitted work is in {}",
            patch.display()
        );
        assert!(message.contains(&named), "{message}");
        assert!(retries(&fixture, &run)?.is_empty());
        assert_eq!(patches(&fixture, &run)?, ["RUN-00000001.patch"]);
        // Opened, the FIFO is an empty object, and git looks once more.
        let _opened = fs::File::options().read(true).write(true).open(&object)?;
        fs::rename(object.with_extension("held"), &object)?;
        earlier.join().map_err(|_| "the reset panicked")??;
        // The Task's next Run does not take what that git left for its own.
        let next = fixture.run().await?;
        refused_the_worktree(&fixture, &next, &patch).await
    }

    /// Checks that `run` ended before its worker started, with an error that
    /// names `patch`.
    async fn refused_the_worktree(fixture: &Fixture, run: &str, patch: &Path) -> TestResult {
        let ended = fixture.ended(run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = fixture.of("run.error", run)?;
        assert_eq!(errors[0]["code"], "worktree_unavailable", "{errors:?}");
        let message = errors[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&patch.display().to_string()), "{message}");
        assert!(message.contains("abc-0001.left"), "{message}");
        assert!(fixture.of("run.session", run)?.is_empty());
        Ok(())
    }

    /// Neither the queued Run nor a new one, however the interrupted Run
    /// ended; the operator hands the worktree back.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_run_starts_in_a_worktree_whose_reset_failed() -> TestResult {
        for cancelled in [false, true] {
            let fixture = fixture("report").await?;
            let state = self::state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            queued(&state, "RUN-00000002", TASK, None).await?;
            let object = stepped.slow_reset(&fixture.main)?;
            stepped.interrupted(&fixture, state, &run).await?;
            boots(&fixture).await?;
            if cancelled {
                let cancel = serde_json::json!({"control": "cancel"});
                fixture.control(run.as_str(), cancel, "cancel").await?;
            }
            let patch = state_patch(&fixture.main, run.as_str());
            refused_the_worktree(&fixture, "RUN-00000002", &patch).await?;

            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            let message = errors[0]["message"].as_str().unwrap_or_default();
            assert!(message.contains(&patch.display().to_string()), "{message}");
            assert!(message.contains("abc-0001.left"), "{message}");
            let ended = fixture.ended(run.as_str()).await?;
            let status = if cancelled { "CANCELLED" } else { "FAILED" };
            assert_eq!(ended["status"], status, "{ended}");
            let next = fixture.run().await?;
            refused_the_worktree(&fixture, &next, &patch).await?;

            fs::rename(object.with_extension("held"), &object)?;
            let root = &stepped.tree.path;
            git(root, &["reset", "--quiet", "--hard", &stepped.base])?;
            fs::remove_file(root.with_file_name("abc-0001.left"))?;
            let again = fixture.dispatch("again").await?;
            let again = again["run"].as_str().ok_or("no Run")?.to_owned();
            assert_eq!(fixture.ended(&again).await?["status"], "COMPLETED");
        }
        Ok(())
    }

    /// The hub serves while a reset goes on, and a cancel of its Run holds.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_reset_holds_up_its_task_and_not_the_boot() -> TestResult {
        for cancelled in [false, true] {
            let fixture = fixture("report").await?;
            let state = self::state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            // A cancelled retry has not failed, so no notice says it did.
            let mut run = launched(&state, "RUN-00000001", TASK).await?;
            if cancelled {
                failed(&state, &run, eawf_model::run::RunExitClass::Oom).await?;
                let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
                open(&state, &retry, TASK).await?;
                status(&state, &retry, RunStatus::Running, None).await?;
                queued(&state, "RUN-00000003", TASK, None).await?;
                run = retry;
            }
            let object = stepped.slow_reset(&fixture.main)?;
            stepped.interrupted(&fixture, state, &run).await?;

            boots(&fixture).await?;

            let last = statuses(&fixture, run.as_str())?.pop().ok_or("no status")?;
            assert_eq!(last["status"], "INTERRUPTED", "{last}");
            assert!(retries(&fixture, &run)?.is_empty());
            // At once, and not only when it comes to the worktree.
            let refused = fixture.dispatch("during").await?;
            let error = &refused["errors"][0];
            assert_eq!(error["code"], "child_scope_active", "{refused}");
            assert_eq!(error["entity_ref"], run.as_str(), "{refused}");
            if cancelled {
                fixture
                    .control(
                        run.as_str(),
                        serde_json::json!({"control": "cancel"}),
                        "cancel",
                    )
                    .await?;
            }
            // Opened, the FIFO lets a git go on that waits on it already. The
            // reset that is not let go on ends at its second limit.
            let _opened = if cancelled {
                let opened = fs::File::options().read(true).write(true).open(&object)?;
                fs::rename(object.with_extension("held"), &object)?;
                Some(opened)
            } else {
                None
            };
            let ended = fixture.ended(run.as_str()).await?;
            if cancelled {
                assert_eq!(ended["status"], "CANCELLED", "{ended}");
                // The next Run of the Task waits until this one is decided.
                let next = fixture.ended("RUN-00000003").await?;
                assert_eq!(next["status"], "COMPLETED", "{next}");
                let notices = of_kind(&fixture, "notice")?;
                assert!(
                    notices
                        .iter()
                        .all(|notice| notice["data"]["code"] != "infrastructure_twice"),
                    "{notices:?}"
                );
                continue;
            }
            assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
            let errors = fixture.of("run.error", run.as_str())?;
            let message = errors[0]["message"].as_str().unwrap_or_default();
            assert!(message.contains("git apply"), "{message}");
        }
        Ok(())
    }

    /// What works in the worktree may have changed it, patch or no patch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_worktree_is_not_said_to_hold_the_work() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let held = eawf_git::hold(&stepped.tree.path)?;
        let patch = fixture.main.with_file_name("saved.patch");

        let saved = stepped.save(&fixture.main, &patch);

        let text = saved.err().ok_or("saved")?.to_string();
        let unknown = "the state of the worktree is not known, and no patch was saved";
        assert!(text.contains(unknown), "{text}");

        // A patch is there, so a reset has begun, whatever stops this one.
        drop(held);
        fs::write(&patch, "the work\n")?;
        fs::write(stepped.tree.git_dir.join("index.lock"), "")?;
        let saved = stepped.save_with(&fixture.main, &patch, false);
        let text = saved.err().ok_or("saved")?.to_string();
        let named = format!(
            "is not known, and the Run's uncommitted work is in {}",
            patch.display()
        );
        assert!(text.contains(&named), "{text}");
        Ok(())
    }

    /// Between the calls of a reset no git holds the worktree.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_to_be_run_once_more_keeps_a_new_run_out_of_the_worktree() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let (path, task) = (&stepped.tree.path, TASK.parse()?);
        let object = stepped.slow_reset(&fixture.main)?;
        let patch = fixture.main.with_file_name("saved.patch");
        let reset = stepped.first_save(&fixture.main, &patch, true)?;
        let reset = reset.ok_or("the first reset ended")?;
        fs::rename(object.with_extension("held"), &object)?;

        let refused = eawf_git::worktree::ensure(&fixture.main, path, &task);

        assert!(
            matches!(&refused, Err(super::WorktreeError::Resetting { task }) if task == TASK),
            "{refused:?}"
        );
        // The operator's dispatch fails like that, and no worker starts.
        let run = fixture.run().await?;
        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors[0]["code"], "worktree_unavailable", "{errors:?}");
        assert!(fixture.of("run.session", &run)?.is_empty());

        reset.run(TEST_LIMITS.finish)?;
        stepped.is_reset()?;
        drop(reset);
        eawf_git::worktree::ensure(&fixture.main, path, &task)?;
        Ok(())
    }

    /// The Task of a Run it moved on from waits for no reset, and its queued
    /// Run ends for that and not for the worktree that was left, whether the
    /// Task moved on before the boot or in the middle of the reset.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_reset_of_a_task_that_moved_on_starts_no_run() -> TestResult {
        for before in [true, false] {
            let task: TaskKey = TASK.parse()?;
            let moved_on = || {
                Body::TaskStatus(eawf_store::record::TaskStatusSet {
                    task: task.clone(),
                    status: eawf_model::status::TaskStatus::Deferred,
                    request: None,
                })
            };
            let fixture = fixture("report").await?;
            let state = self::state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            queued(&state, "RUN-00000002", TASK, None).await?;
            if before {
                write(&state, moved_on()).await?;
            }
            stepped.slow_reset(&fixture.main)?;
            stepped.interrupted(&fixture, state, &run).await?;

            boots(&fixture).await?;

            let last = statuses(&fixture, run.as_str())?.pop().ok_or("no status")?;
            if before {
                // It ended in the boot, so nothing goes on after it.
                assert_eq!(last["status"], "FAILED", "{last}");
            } else {
                assert_eq!(last["status"], "INTERRUPTED", "{last}");
                write(&*self::state(&fixture).await?, moved_on()).await?;
            }
            let ended = fixture.ended(run.as_str()).await?;
            assert_eq!(ended["exit_class"], "hub_restart", "{ended}");
            assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors[0]["code"], "worktree_timed_out", "{errors:?}");
            let patch = state_patch(&fixture.main, run.as_str());
            assert!(fs::read_to_string(&patch)?.contains("+unsaved change"));
            assert!(retries(&fixture, &run)?.is_empty());
            assert!(stepped.tree.path.with_file_name("abc-0001.left").exists());
            let next = fixture.ended("RUN-00000002").await?;
            assert_eq!(next["status"], "CANCELLED", "{next}");
            let errors = fixture.of("run.error", "RUN-00000002")?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "task_moved_on", "{errors:?}");
        }
        Ok(())
    }

    /// The first call moved the branch and was killed before it ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_that_finds_the_branch_moved_is_done() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let reset = super::Reset {
            tree: stepped.tree.path.clone(),
            branch: format!("refs/heads/{}", stepped.tree.branch),
            target: stepped.base.clone(),
            current: stepped.step.clone(),
            saved: super::Saved {
                patch: fixture.main.with_file_name("saved.patch"),
                earlier: Vec::new(),
                on: stepped.base.clone(),
            },
            _held: eawf_git::hold(&stepped.tree.path)?,
        };

        reset.run(TEST_LIMITS.call)?;
        reset.run(TEST_LIMITS.call)?;

        stepped.is_reset()?;
        let elsewhere = super::Reset {
            target: stepped.step.clone(),
            ..reset
        };
        assert!(
            elsewhere.run(TEST_LIMITS.call).is_err(),
            "a branch somebody else moved is no success"
        );
        Ok(())
    }

    /// A git that outlived its kill may still write, so the worktree is
    /// neither reset nor given to a retry.
    #[test]
    fn a_git_call_that_may_still_run_keeps_the_worktree() {
        for gone in [true, false] {
            let error = eawf_git::GitError::TimedOut {
                command: "read-tree HEAD".to_owned(),
                seconds: 60,
                gone,
            };
            let unsaved = super::unsaved("git read-tree", error);
            assert_eq!(unsaved.keeps_the_worktree(), !gone, "{unsaved}");
        }
    }

    /// A retry whose worktree could not be read in time is the Task's last
    /// Run as well, after a further restart too.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_retry_whose_save_timed_out_gets_no_second_retry() -> TestResult {
        use eawf_model::run::RunExitClass;

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &first, RunExitClass::Oom).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
        open(&state, &retry, TASK).await?;
        status(&state, &retry, RunStatus::Running, None).await?;
        let waits_on = object(&fixture.main, &format!("{}^{{tree}}", stepped.step))?;
        let held = fs::read(&waits_on)?;
        fifo(&waits_on)?;
        stepped.interrupted(&fixture, state, &retry).await?;

        boots(&fixture).await?;

        fs::remove_file(&waits_on)?;
        fs::write(&waits_on, held)?;
        let ended = fixture.ended(retry.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = fixture.of("run.error", retry.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "worktree_timed_out");
        let text = one_notice(&fixture, "infrastructure_twice").await?;
        assert!(text.contains(retry.as_str()), "{text}");
        for _ in 0..2 {
            assert!(retries(&fixture, &retry)?.is_empty());
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;
        }
        assert!(retries(&fixture, &retry)?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_removes_the_run_homes_with_no_project_in_their_name() -> TestResult {
        let fixture = fixture("report").await?;
        let runs = &fixture.hub.workers.runs;
        for home in ["RUN-00000001", "ABC-RUN-00000001", "notes"] {
            fs::create_dir_all(runs.join(home).join("home"))?;
        }

        at_boot(&fixture.hub).await;

        assert!(!runs.join("RUN-00000001").exists());
        assert!(runs.join("ABC-RUN-00000001").exists());
        assert!(runs.join("notes").exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_of_one_repository_leaves_the_same_run_key_of_another_alone() -> TestResult {
        let live = fixture("sleep").await?;
        let killed = live.beside("DEF").await?;
        let run: RunKey = live.run().await?.parse()?;
        live.wait_for("run.phase", run.as_str(), |phase| phase["phase"] == "hello")
            .await?;
        let state = state(&killed).await?;
        let task = killed.task();
        assert_eq!(launched(&state, run.as_str(), &task).await?, run);

        let recovered = recover(&killed.hub, &state).await?;

        assert_eq!(recovered.marked, std::slice::from_ref(&run));
        let status = killed.ended(run.as_str()).await?;
        assert_eq!(status["exit_class"], "hub_restart", "{status}");
        let queue = live.queue().await?;
        assert_eq!(queue["runs"][0]["status"], "RUNNING", "{queue}");
        assert!(live.run_home(run.as_str()).exists(), "its home stays");
        let cancel = json!({"control": "cancel"});
        let answer = live.control(run.as_str(), cancel.clone(), "cancel").await?;
        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        assert_eq!(live.of("run.launch", run.as_str())?.len(), 1);
        let again = recovered.dispatched.first().ok_or("no second dispatch")?;
        killed.control(again.as_str(), cancel, "cancel").await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_keeps_the_run_home_the_session_lives_in() -> TestResult {
        let fixture = fixture("sleep").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        // The provider keeps the session's transcript in the Run home,
        // which a killed hub leaves behind.
        let transcript = fixture
            .run_home(run.as_str())
            .join("home")
            .join("session.jsonl");
        fs::create_dir_all(transcript.parent().ok_or("no parent")?)?;
        fs::write(&transcript, "the session so far\n")?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        fixture
            .wait_for("run.phase", run.as_str(), |phase| phase["phase"] == "hello")
            .await?;
        assert_eq!(
            fs::read_to_string(&transcript)?,
            "the session so far\n",
            "the resumed worker starts on the Run home its session left"
        );
        let cancel = fixture
            .control(run.as_str(), json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        Ok(())
    }

    /// Starts a process in the user scope `scope` and waits for the scope.
    async fn survivor(scope: &str) -> Result<Survivor, Box<dyn Error>> {
        let mut survivor = Survivor {
            child: eawf_layout::process::command(eawf_jail::linux::SYSTEMD_RUN)
                .args(["--user", "--scope", "--quiet"])
                .arg(format!("--unit={scope}"))
                .args(["/usr/bin/sleep", "300"])
                .stdin(std::process::Stdio::null())
                .spawn()?,
            scope: scope.to_owned(),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !scope_active(scope)? {
            if let Some(status) = survivor.child.try_wait()? {
                return Err(format!("the scope {scope} did not start: {status}").into());
            }
            if std::time::Instant::now() > deadline {
                return Err(format!("the scope {scope} did not start").into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok(survivor)
    }

    /// Whether the user scope `scope` is active.
    fn scope_active(scope: &str) -> Result<bool, Box<dyn Error>> {
        let output = eawf_layout::process::command("systemctl")
            .args(["--user", "is-active", &format!("{scope}.scope")])
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(output.status.success())
    }

    /// Writes that `run` ended FAILED with `class`.
    async fn failed(
        state: &RepoState,
        run: &RunKey,
        class: eawf_model::run::RunExitClass,
    ) -> TestResult {
        let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
        set.exit_class = Some(class);
        write(state, Body::RunStatus(set)).await
    }

    /// The Runs created as a retry of `run`.
    fn retries(fixture: &Fixture, run: &RunKey) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(of_kind(fixture, "entity.created")?
            .into_iter()
            .map(|record| record["data"]["entity"].clone())
            .filter_map(|entity| {
                let row = entity.as_object()?.values().find(|row| row.is_object());
                let row = row.unwrap_or(&entity);
                (row["retry_of"] == run.as_str()).then(|| row["key"].as_str().map(str::to_owned))?
            })
            .collect())
    }

    /// Starts the hub as boot does; an error when that takes longer than a
    /// hub that waits on nothing needs.
    async fn boots(fixture: &Fixture) -> TestResult {
        tokio::time::timeout(std::time::Duration::from_secs(45), at_boot(&fixture.hub))
            .await
            .map_err(|_| "the hub did not boot".into())
    }

    fn fifo(file: &Path) -> TestResult {
        if fs::symlink_metadata(file).is_ok() {
            fs::remove_file(file)?;
        }
        let made = eawf_layout::process::command("mkfifo")
            .arg(file)
            .stdin(std::process::Stdio::null())
            .status()?;
        assert!(made.success(), "{}", file.display());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fifo_the_run_left_in_its_worktree_ends_the_run_and_the_hub_boots() -> TestResult {
        // A Run without a session has its worktree saved; one with a session
        // goes on in it.
        for (file, with_session) in [("HEAD", false), ("index", false), ("HEAD", true)] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            if with_session {
                session(&state, &run).await?;
            }
            let tree = eawf_git::worktree::ensure(
                &fixture.main,
                &state.repo().worktree("abc-0001"),
                &TASK.parse()?,
            )?;
            fs::write(tree.path.join("unsaved.txt"), "unsaved\n")?;
            let file = tree.git_dir.join(file);
            fifo(&file)?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let ended = fixture.ended(run.as_str()).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            let message = errors[0]["message"].as_str().unwrap_or_default();
            assert!(message.contains(&file.display().to_string()), "{message}");
            assert!(message.contains("found a FIFO"), "{message}");
            assert!(tree.path.join("unsaved.txt").is_file());

            // The next start does not take the refusal for a lost retry.
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;
            assert!(retries(&fixture, &run)?.is_empty());
        }
        Ok(())
    }

    /// How long the git calls of these tests may take: a loaded machine runs
    /// each well within it, and one waits it out.
    const TEST_LIMITS: super::Limits = super::Limits {
        call: std::time::Duration::from_secs(5),
        finish: std::time::Duration::from_secs(6),
    };

    /// The file that holds the object `name` of the repository `main`.
    fn object(main: &Path, name: &str) -> Result<std::path::PathBuf, Box<dyn Error>> {
        let id = git(main, &["rev-parse", name])?;
        let (folder, file) = id.split_at(2);
        Ok(main.join(".git/objects").join(folder).join(file))
    }

    /// A Task worktree one commit after `base`, with uncommitted work.
    struct Stepped {
        tree: eawf_git::worktree::TaskWorktree,
        /// The commit the reset goes back to. It has `gone.txt`, which the
        /// Task's commit removed, and another `step.txt`.
        base: String,
        /// The Task's commit.
        step: String,
    }

    impl Stepped {
        fn new(fixture: &Fixture, state: &RepoState) -> Result<Self, Box<dyn Error>> {
            let main = &fixture.main;
            for name in ["dirty.txt", "gone.txt", "step.txt"] {
                fs::write(main.join(name), format!("{name} of the base\n"))?;
            }
            git(main, &["add", "dirty.txt", "gone.txt", "step.txt"])?;
            git(main, &["commit", "--quiet", "-m", "base"])?;
            let base = git(main, &["rev-parse", "HEAD"])?;
            let tree = eawf_git::worktree::ensure(
                main,
                &state.repo().worktree("abc-0001"),
                &TASK.parse()?,
            )?;
            let root = &tree.path;
            fs::write(root.join("step.txt"), "the step\n")?;
            fs::write(root.join("added.txt"), "added by the step\n")?;
            git(root, &["rm", "--quiet", "gone.txt"])?;
            git(root, &["add", "step.txt", "added.txt"])?;
            git(
                root,
                &[
                    "-c",
                    "user.name=n",
                    "-c",
                    "user.email=",
                    "commit",
                    "--quiet",
                    "-m",
                    "step",
                ],
            )?;
            let step = git(root, &["rev-parse", "HEAD"])?;
            fs::write(root.join("dirty.txt"), "unsaved change\n")?;
            Ok(Self { tree, base, step })
        }

        /// Puts a FIFO in place of the object of the base's `step.txt`, on
        /// which a reset waits once it wrote `gone.txt`, and a save before.
        fn slow_files(&self, main: &Path) -> Result<std::path::PathBuf, Box<dyn Error>> {
            let object = object(main, &format!("{}:step.txt", self.base))?;
            fs::copy(&object, object.with_extension("held"))?;
            fifo(&object)?;
            Ok(object)
        }

        /// Puts a FIFO in place of the log of the Task branch, which git
        /// first opens when the reset moves the branch. Its copy is beside
        /// it, with the extension `held`.
        fn slow_reset(&self, main: &Path) -> Result<std::path::PathBuf, Box<dyn Error>> {
            let log = main.join(format!(".git/logs/refs/heads/{}", self.tree.branch));
            fs::copy(&log, log.with_extension("held"))?;
            fifo(&log)?;
            Ok(log)
        }

        /// Puts the log [`Self::slow_reset`] took away back once the first
        /// reset waits on the FIFO, which it goes on doing. The reset begins
        /// once the patch is there; were it slower than the pause, it would
        /// not wait and the test would prove less.
        fn slow_once(
            &self,
            main: &Path,
        ) -> Result<std::thread::JoinHandle<std::io::Result<()>>, Box<dyn Error>> {
            use std::time::{Duration, Instant};

            let object = self.slow_reset(main)?;
            let written = state_patch(main, "RUN-00000001");
            Ok(std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !written.exists() {
                    if Instant::now() > deadline {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_secs(1));
                fs::rename(object.with_extension("held"), &object)
            }))
        }

        /// Writes that `run` worked in the worktree and that the base is the
        /// Task's last committed step, then stops the hub.
        async fn interrupted(
            &self,
            fixture: &Fixture,
            state: Arc<RepoState>,
            run: &RunKey,
        ) -> TestResult {
            let tree = git(
                &fixture.main,
                &["rev-parse", &format!("{}^{{tree}}", self.base)],
            )?;
            journal_commit(&state, run, &self.base, &tree).await?;
            kill(fixture, state).await?;
            Ok(())
        }

        /// Checks that the worktree holds the files of the base and no other.
        fn is_reset(&self) -> TestResult {
            let root = &self.tree.path;
            assert_eq!(git(root, &["rev-parse", "HEAD"])?, self.base);
            assert_eq!(git(root, &["status", "--porcelain"])?, "");
            for name in ["dirty.txt", "gone.txt", "step.txt"] {
                let held = fs::read_to_string(root.join(name))?;
                assert_eq!(held, format!("{name} of the base\n"));
            }
            assert!(!root.join("added.txt").exists());
            Ok(())
        }

        fn save(&self, main: &Path, patch: &Path) -> Result<(), super::Unsaved> {
            self.save_with(main, patch, true)
        }

        fn save_with(&self, main: &Path, patch: &Path, gone: bool) -> Result<(), super::Unsaved> {
            self.first_save(main, patch, gone)?
                .map_or(Ok(()), |reset| reset.run(TEST_LIMITS.finish))
        }

        /// Saves the worktree and returns the reset that is to be run again.
        fn first_save(
            &self,
            main: &Path,
            patch: &Path,
            gone: bool,
        ) -> Result<Option<super::Reset>, super::Unsaved> {
            let failed = |error: &dyn std::fmt::Display| super::Unsaved::failed(&error.to_string());
            super::save_and_reset(&super::Save {
                main,
                path: &self.tree.path,
                task: &TASK.parse().map_err(|error| failed(&error))?,
                target: Some(
                    &ObjectId::try_from(self.base.clone())
                        .map_err(|error| failed(&error.to_string()))?,
                ),
                run: &"RUN-00000001".parse().map_err(|error| failed(&error))?,
                patch,
                gone,
                late: true,
                limit: TEST_LIMITS.call,
            })
        }

        /// The lock files git left for the worktree and its branch.
        fn locks(&self, main: &Path) -> Vec<std::path::PathBuf> {
            [
                self.tree.git_dir.join("index.lock"),
                self.tree.git_dir.join("HEAD.lock"),
                main.join(format!(".git/refs/heads/{}.lock", self.tree.branch)),
            ]
            .into_iter()
            .filter(|lock| lock.exists())
            .collect()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_git_call_killed_before_the_patch_leaves_the_work_and_no_lock() -> TestResult {
        // Which file of the repository git waits on, or the tree of the
        // Task's commit, and the call that waits.
        for (file, call) in [
            (None, "git read-tree"),
            (Some("exclude"), "git read-tree"),
            (Some("attributes"), "git diff"),
        ] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let root = &stepped.tree.path;
            fs::write(root.join("new.txt"), "new\n")?;
            let waits_on = match file {
                Some(name) => fixture.main.join(".git/info").join(name),
                None => object(&fixture.main, &format!("{}^{{tree}}", stepped.step))?,
            };
            fs::create_dir_all(waits_on.parent().ok_or("no parent")?)?;
            let held = fs::read(&waits_on).ok();
            fifo(&waits_on)?;
            // git takes the index's lock at the end of a diff, which this one
            // never comes to: the lock is made once git waits on the FIFO,
            // which stays open so that git goes on waiting.
            let late_lock = (call == "git diff").then(|| {
                let (waits_on, lock) = (waits_on.clone(), stepped.tree.git_dir.join("index.lock"));
                std::thread::spawn(move || {
                    let writer = fs::File::options().write(true).open(waits_on)?;
                    fs::write(lock, "").map(|()| writer)
                })
            });
            let patch = fixture.main.with_file_name("saved.patch");

            let saved = stepped.save(&fixture.main, &patch);

            if let Some(late_lock) = late_lock {
                late_lock.join().map_err(|_| "the lock was not made")??;
            }
            let Err(
                unsaved @ super::Unsaved::TimedOut {
                    work: super::Work::Worktree,
                    ..
                },
            ) = saved
            else {
                return Err(format!("{call}: {saved:?}").into());
            };
            let text = unsaved.to_string();
            assert!(
                text.starts_with(&format!("{call} did not end within 5 s")),
                "{text}"
            );
            assert!(!patch.exists(), "{call}");
            assert_eq!(
                stepped.locks(&fixture.main),
                Vec::<std::path::PathBuf>::new()
            );
            assert_eq!(git(root, &["rev-parse", "HEAD"])?, stepped.step, "{call}");
            assert_eq!(
                fs::read_to_string(root.join("dirty.txt"))?,
                "unsaved change\n"
            );
            assert_eq!(fs::read_to_string(root.join("new.txt"))?, "new\n");
            fs::remove_file(&waits_on)?;
            if let Some(held) = held {
                fs::write(&waits_on, held)?;
            }
            git(root, &["add", "--all"])?;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_killed_at_its_limit_names_the_patch_that_restores_the_work() -> TestResult {
        // git opens the branch's log once it holds the branch's lock.
        let call = "git update-ref";
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let root = &stepped.tree.path;
        fs::write(root.join("new.txt"), "new\n")?;
        let waits_on = stepped.slow_reset(&fixture.main)?;
        let patch = fixture.main.with_file_name("saved.patch");

        let saved = stepped.save(&fixture.main, &patch);

        let Err(
            unsaved @ super::Unsaved::TimedOut {
                work: super::Work::Saved(_),
                ..
            },
        ) = saved
        else {
            return Err(format!("{call}: {saved:?}").into());
        };
        let text = unsaved.to_string();
        assert!(
            text.starts_with(&format!("{call} did not end within 6 s")),
            "{text}"
        );
        let path = patch.display().to_string();
        assert!(text.contains(&path), "{text}");
        assert!(
            text.contains(&format!("git reset --hard {}", stepped.base)),
            "{text}"
        );
        assert_eq!(
            stepped.locks(&fixture.main),
            Vec::<std::path::PathBuf>::new()
        );
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, stepped.step, "{call}");

        // What the text says brings the work back.
        fs::remove_file(waits_on)?;
        git(root, &["reset", "--quiet", "--hard", &stepped.base])?;
        git(root, &["apply", &path])?;
        for (name, held) in [
            ("dirty.txt", "unsaved change\n"),
            ("new.txt", "new\n"),
            ("step.txt", "the step\n"),
            ("added.txt", "added by the step\n"),
        ] {
            assert_eq!(fs::read_to_string(root.join(name))?, held, "{call} {name}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_killed_while_it_writes_the_files_leaves_no_lock() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        stepped.slow_files(&fixture.main)?;
        let reset = super::Reset {
            tree: stepped.tree.path.clone(),
            branch: format!("refs/heads/{}", stepped.tree.branch),
            current: stepped.step.clone(),
            target: stepped.base.clone(),
            saved: super::Saved {
                patch: fixture.main.with_file_name("saved.patch"),
                earlier: Vec::new(),
                on: stepped.base.clone(),
            },
            _held: eawf_git::hold(&stepped.tree.path)?,
        };

        let killed = reset.run(TEST_LIMITS.call);

        let text = killed.err().ok_or("it ended")?.to_string();
        assert!(text.starts_with("git read-tree did not end"), "{text}");
        assert!(text.contains("saved.patch"), "{text}");
        assert!(stepped.tree.path.join("gone.txt").exists(), "it had begun");
        assert_eq!(
            stepped.locks(&fixture.main),
            Vec::<std::path::PathBuf>::new()
        );
        let head = git(&stepped.tree.path, &["rev-parse", "HEAD"])?;
        assert_eq!(head, stepped.step);
        Ok(())
    }

    /// As when the hub stopped between a commit and its journal record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_no_record_names_is_in_the_patch() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let root = &stepped.tree.path;
        let patch = fixture.main.with_file_name("saved.patch");

        stepped.save(&fixture.main, &patch)?;

        stepped.is_reset()?;
        let text = fs::read_to_string(&patch)?;
        for commit in [&stepped.base, &stepped.step] {
            assert!(text.contains(commit), "{text}");
        }
        git(root, &["apply", &patch.display().to_string()])?;
        for (name, held) in [
            ("dirty.txt", "unsaved change\n"),
            ("step.txt", "the step\n"),
            ("added.txt", "added by the step\n"),
        ] {
            assert_eq!(fs::read_to_string(root.join(name))?, held, "{name}");
        }
        assert!(!root.join("gone.txt").exists());
        Ok(())
    }

    /// Checks another branch out in the main checkout, so its HEAD is not
    /// the base of the Task branch, and returns the reference of the base.
    fn leave_the_base(main: &Path) -> Result<String, Box<dyn Error>> {
        let base = git(main, &["symbolic-ref", "HEAD"])?;
        git(main, &["checkout", "--quiet", "-b", "elsewhere"])?;
        Ok(base)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_to_reset_to_that_git_cannot_read_changes_no_file_and_ends_the_run()
    -> TestResult {
        const LOST: &str = "1234567890123456789012345678901234567890";
        // The base of the Task branch, or the commit of a recorded step.
        for (held, is_step) in [(LOST, false), ("junk", false), (LOST, true)] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            let named = if is_step {
                journal_commit(&state, &run, held, held).await?;
                held.to_owned()
            } else {
                let base = leave_the_base(&fixture.main)?;
                fs::write(fixture.main.join(".git").join(&base), format!("{held}\n"))?;
                base
            };
            let root = &stepped.tree.path;
            fs::write(root.join("staged.txt"), "staged\n")?;
            git(root, &["add", "staged.txt"])?;
            let status = git(root, &["status", "--porcelain"])?;
            let index = fs::read(stepped.tree.git_dir.join("index"))?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let after = fs::read(stepped.tree.git_dir.join("index"))?;
            assert!(after == index, "the index is another");
            assert_eq!(git(root, &["status", "--porcelain"])?, status);
            assert_eq!(git(root, &["rev-parse", "HEAD"])?, stepped.step);
            assert!(!state_patch(&fixture.main, run.as_str()).exists());
            let ended = fixture.ended(run.as_str()).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "worktree_not_saved");
            let message = errors[0]["message"].as_str().unwrap_or_default();
            assert!(message.contains(&named), "{message}");
            assert!(retries(&fixture, &run)?.is_empty());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_whose_base_is_gone_is_reset_from_the_head_of_main() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let base = leave_the_base(&fixture.main)?;
        git(&fixture.main, &["update-ref", "-d", &base])?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["worktree_disposition"], "reset_saved", "{ended}");
        let patch = fs::read_to_string(state_patch(&fixture.main, run.as_str()))?;
        assert!(patch.contains("+unsaved change"), "{patch}");
        let retried = fixture.ended("RUN-00000002").await?;
        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        stepped.is_reset()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_save_keeps_the_patch_of_the_first() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let patch = fixture.main.with_file_name("saved.patch");
        fs::write(&patch, "the first\n")?;
        fs::write(patch.with_extension("2.patch"), "the second\n")?;

        stepped
            .save(&fixture.main, &patch)
            .map_err(|error| error.to_string())?;

        assert_eq!(fs::read_to_string(&patch)?, "the first\n");
        let third = fs::read_to_string(patch.with_extension("3.patch"))?;
        assert!(third.contains("+unsaved change"), "{third}");
        let root = &stepped.tree.path;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, stepped.base);
        assert_eq!(git(root, &["status", "--porcelain"])?, "");
        Ok(())
    }

    /// The patches recovery wrote for `run`.
    fn patches(fixture: &Fixture, run: &RunKey) -> Result<Vec<String>, Box<dyn Error>> {
        let folder = state_patch(&fixture.main, run.as_str());
        let folder = folder.parent().ok_or("no parent")?;
        let mut names = Vec::new();
        for entry in fs::read_dir(folder)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_killed_once_is_finished_before_the_retry_starts() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let released = stepped.slow_once(&fixture.main)?;
        stepped.interrupted(&fixture, state, &run).await?;

        boots(&fixture).await?;

        released
            .join()
            .map_err(|_| "the object was not put back")??;
        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["worktree_disposition"], "reset_saved", "{ended}");
        assert!(fixture.of("run.error", run.as_str())?.is_empty());
        // The retry is written after the end of the Run it retries.
        let retried = fixture.ended("RUN-00000002").await?;
        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        assert_eq!(retries(&fixture, &run)?, ["RUN-00000002"]);
        stepped.is_reset()
    }

    /// No Run starts in a worktree that is reset in part.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reset_killed_twice_ends_the_run_with_its_patch_and_no_retry() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        stepped.slow_reset(&fixture.main)?;
        stepped.interrupted(&fixture, state, &run).await?;

        boots(&fixture).await?;

        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "hub_restart", "{ended}");
        assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "worktree_timed_out");
        let message = errors[0]["message"].as_str().unwrap_or_default();
        let patch = state_patch(&fixture.main, run.as_str());
        assert!(message.contains(&patch.display().to_string()), "{message}");
        assert!(fs::read_to_string(&patch)?.contains("+unsaved change"));
        assert!(retries(&fixture, &run)?.is_empty());

        // The next start leaves it at that.
        let state = self::state(&fixture).await?;
        kill(&fixture, state).await?;
        boots(&fixture).await?;
        assert!(retries(&fixture, &run)?.is_empty());
        assert_eq!(patches(&fixture, &run)?, ["RUN-00000001.patch"]);
        Ok(())
    }

    /// As a git of the worker killed with the Run leaves them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_the_runs_git_left_is_removed_once_the_run_is_gone() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        for name in ["index.lock", "HEAD.lock"] {
            fs::write(stepped.tree.git_dir.join(name), "")?;
        }
        stepped.interrupted(&fixture, state, &run).await?;

        boots(&fixture).await?;

        assert_eq!(retries(&fixture, &run)?, ["RUN-00000002"]);
        let retried = fixture.ended("RUN-00000002").await?;
        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        assert_eq!(patches(&fixture, &run)?, ["RUN-00000001.patch"]);
        stepped.is_reset()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_that_cannot_be_saved_ends_the_run_with_the_reason() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        // No git makes a folder of that name, so it is no lock to remove.
        fs::create_dir(stepped.tree.git_dir.join("index.lock"))?;
        stepped.interrupted(&fixture, state, &run).await?;

        for _ in 0..2 {
            boots(&fixture).await?;

            let ended = fixture.ended(run.as_str()).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "worktree_not_saved");
            let message = errors[0]["message"].as_str().unwrap_or_default();
            assert!(message.contains("index.lock"), "{message}");
            assert!(retries(&fixture, &run)?.is_empty());
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
        }
        assert!(stepped.tree.path.join("added.txt").exists());
        Ok(())
    }

    /// A resume that no route takes comes before the save, which must still
    /// find the lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resume_takes_no_lock_a_process_of_the_run_may_still_hold() -> TestResult {
        for (gone, name) in [
            (false, "index.lock"),
            (false, "HEAD.lock"),
            (true, "index.lock"),
        ] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            let lock = stepped.tree.git_dir.join(name);
            fs::write(&lock, "")?;
            let index = fs::read(stepped.tree.git_dir.join("index"))?;
            let facts = super::read_facts(&state).await?;
            let task = TASK.parse()?;
            let interrupted = super::Interrupted {
                run,
                binding: RunBinding::Task(TASK.parse()?),
                retry_of: None,
                gone,
            };

            let start = super::resume(&fixture.hub, &state, &facts, &task, &interrupted, "session")
                .await
                .ok_or("no route")?;

            let case = format!("{name}, gone {gone}");
            assert_eq!(lock.exists(), !gone, "{case}");
            let unlisted = start.prompt.contains("could not list these files");
            assert_eq!(unlisted, !gone, "{case}: {}", start.prompt);
            if !gone {
                assert_eq!(
                    fs::read(stepped.tree.git_dir.join("index"))?,
                    index,
                    "{case}"
                );
                let patch = fixture.main.with_file_name("saved.patch");
                let saved = stepped.save_with(&fixture.main, &patch, gone);
                assert!(
                    matches!(&saved, Err(super::Unsaved::Failed { .. })),
                    "{case}: {saved:?}"
                );
            }
        }
        Ok(())
    }

    /// Recovery knows of no process that an earlier hub left, so a lock one
    /// may hold stays. The pause keeps the Runs of a boot from starting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_at_boot_takes_no_lock_an_earlier_process_may_still_hold() -> TestResult {
        use eawf_model::run::RunExitClass;

        for site in ["interrupted", "queued", "owed a retry"] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let lock = stepped.tree.git_dir.join("HEAD.lock");
            fs::write(&lock, "")?;
            let hour = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
            let limited = eawf_store::record::PauseCause::RateLimited;
            paused(&state, Some(hour), limited).await?;

            let waits = if site == "queued" {
                queued(&state, "RUN-00000001", TASK, None).await?
            } else {
                let run = launched(&state, "RUN-00000001", TASK).await?;
                if site == "interrupted" {
                    let interrupted = super::Interrupted {
                        run: run.clone(),
                        binding: RunBinding::Task(TASK.parse()?),
                        retry_of: None,
                        gone: false,
                    };
                    let facts = super::read_facts(&state).await?;
                    let ready = super::Ready::Ends(Ok(super::WorktreeDisposition::ResetSaved));
                    let mut recovered = super::Recovered::default();
                    let hub = &fixture.hub;
                    super::decide(hub, &state, &facts, &interrupted, ready, &mut recovered)
                        .await
                        .ok_or("no retry")?;
                } else {
                    failed(&state, &run, RunExitClass::Crash).await?;
                }
                "RUN-00000002".parse()?
            };
            kill(&fixture, state).await?;
            if site != "interrupted" {
                boots(&fixture).await?;
                assert!(holds(&fixture), "{site}");
            }

            assert!(lock.exists(), "{site}");
            let created = of_kind(&fixture, "entity.created")?;
            let made = |record: &Value| record["data"].to_string().contains(waits.as_str());
            assert!(created.iter().any(made), "{site}: {created:?}");
            assert!(
                of_kind(&fixture, "notice")?
                    .iter()
                    .all(|notice| { notice["data"]["code"] != "admission_waiting" })
            );
        }
        Ok(())
    }

    /// A process that an earlier hub left outlives the worker of a Run that
    /// this hub resumed or took from the queue.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_knows_no_more_of_earlier_processes_than_its_run() -> TestResult {
        use crate::worker::supervise::{Channels, supervise};

        for gone in [false, true] {
            let fixture = fixture("crash").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let run = queued(&state, "RUN-00000001", TASK, None).await?;
            let hub = &fixture.hub;
            let task = TASK.parse()?;
            let start = crate::ops::dispatch::start_for(hub, &state, &task, run.clone(), gone)
                .await
                .map_err(|no_start| format!("{no_start:?}"))?;
            let Channels {
                controls,
                status,
                entry: _live,
            } = hub.workers.register(&run, state.project());

            let (mut retry, channels) = supervise(hub, &state, start, controls, &status)
                .await
                .ok_or("no retry")?;

            assert_eq!(retry.gone, gone);
            // With no session to resume, the retry gets a new packet.
            retry.retry_of.as_mut().ok_or("no retry")?.left = super::Left::default();
            let lock = stepped.tree.git_dir.join("HEAD.lock");
            fs::write(&lock, "")?;
            let Channels {
                controls, status, ..
            } = channels;
            supervise(hub, &state, retry, controls, &status).await;
            assert_eq!(lock.exists(), !gone, "gone {gone}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_stays_while_a_process_of_the_run_may_still_run() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let patch = fixture.main.with_file_name("saved.patch");
        let lock = stepped.tree.git_dir.join("HEAD.lock");
        fs::write(&lock, "")?;

        let saved = stepped.save_with(&fixture.main, &patch, false);

        let Err(
            unsaved @ super::Unsaved::Failed {
                work: super::Work::Worktree,
                ..
            },
        ) = saved
        else {
            return Err(format!("{saved:?}").into());
        };
        assert!(unsaved.to_string().contains("HEAD.lock"), "{unsaved}");
        assert!(lock.exists() && !patch.exists());
        fs::remove_file(&lock)?;
        stepped
            .save_with(&fixture.main, &patch, false)
            .map_err(|error| error.to_string())?;
        stepped.is_reset()
    }

    /// Worktrees are added until git's list names another one first, so that
    /// the entry that claims the Task's worktree comes before its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_entry_of_another_task_that_claims_the_worktree_does_not_stop_its_reset()
    -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let main = &fixture.main;
        let own = &stepped.tree.git_dir;
        let mut first = own.clone();
        for number in 2..40 {
            let key = format!("ABC-{number:04}");
            let path = state.repo().worktree(&key.to_lowercase());
            eawf_git::worktree::ensure(main, &path, &key.parse()?)?;
            let entries = own.parent().ok_or("no parent")?;
            first = fs::read_dir(entries)?.next().ok_or("no entry")??.path();
            if first.file_name() != own.file_name() {
                break;
            }
        }
        assert_ne!(first.file_name(), own.file_name());
        fs::copy(own.join("gitdir"), first.join("gitdir"))?;
        let head = fs::read(first.join("HEAD"))?;

        stepped
            .save(main, &main.with_file_name("saved.patch"))
            .map_err(|error| error.to_string())?;

        stepped.is_reset()?;
        let path = &stepped.tree.path;
        assert!(!path.with_file_name("abc-0001.left").exists());
        assert_eq!(
            eawf_git::worktree::ensure(main, path, &TASK.parse()?)?,
            stepped.tree
        );
        assert_eq!(fs::read(first.join("HEAD"))?, head);
        Ok(())
    }

    /// One the Run made must not earn it a retry at each restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fifo_git_reads_in_any_folder_counts_as_a_redirected_worktree() -> TestResult {
        for name in [".gitignore", ".gitattributes", "folder/.gitignore"] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            let file = stepped.tree.path.join(name);
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            fs::write(file.with_file_name("new.txt"), "new\n")?;
            fifo(&file)?;

            let saved = stepped.save(&fixture.main, &fixture.main.with_file_name("saved.patch"));

            let Err(super::Unsaved::Redirected(text)) = saved else {
                return Err(format!("{name}: {saved:?}").into());
            };
            assert!(text.contains(&file.display().to_string()), "{text}");
        }
        Ok(())
    }

    /// Settings of the operator that change what `git diff` prints.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_patch_applies_whatever_the_operators_diff_settings_are() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let main = &fixture.main;
        let long: String = (0..60).map(|line| format!("line {line}\n\n")).collect();
        fs::write(main.join("long.txt"), &long)?;
        git(main, &["add", "long.txt"])?;
        let stepped = Stepped::new(&fixture, &state)?;
        let root = &stepped.tree.path;
        let changed = long
            .replace("line 7\n", "seven\n")
            .replace("line 12\n", "twelve \n");
        fs::write(root.join("long.txt"), &changed)?;
        fs::rename(root.join("step.txt"), root.join("moved.txt"))?;
        fs::write(root.join("bytes"), [0_u8, 159, 146, 150])?;
        for (key, value) in [
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
            ("color.ui", "always"),
            ("color.diff", "always"),
            ("diff.context", "0"),
            ("diff.interHunkContext", "9"),
            ("diff.renames", "copies"),
            ("diff.relative", "true"),
            ("diff.orderFile", "/no/such/file"),
            ("diff.ignoreSubmodules", "all"),
            ("diff.wsErrorHighlight", "all"),
            ("diff.suppressBlankEmpty", "true"),
            ("diff.submodule", "log"),
            ("diff.colorMoved", "zebra"),
            ("diff.wordRegex", "."),
            ("diff.algorithm", "patience"),
            ("diff.autoRefreshIndex", "false"),
            ("core.quotePath", "false"),
        ] {
            git(main, &["config", key, value])?;
        }
        let patch = main.with_file_name("saved.patch");

        stepped
            .save(main, &patch)
            .map_err(|error| error.to_string())?;

        assert_eq!(fs::read_to_string(root.join("long.txt"))?, long);
        git(root, &["reset", "--quiet", "--hard", &stepped.base])?;
        git(root, &["apply", &patch.to_string_lossy()])?;
        assert_eq!(fs::read_to_string(root.join("long.txt"))?, changed);
        assert_eq!(fs::read_to_string(root.join("moved.txt"))?, "the step\n");
        assert!(!root.join("step.txt").exists());
        assert_eq!(fs::read(root.join("bytes"))?, [0_u8, 159, 146, 150]);
        assert_eq!(
            fs::read_to_string(root.join("dirty.txt"))?,
            "unsaved change\n"
        );
        Ok(())
    }

    /// `diff.submodule` makes git start a second git in a submodule that
    /// changed, which reads the configuration the Run wrote there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saving_a_worktree_starts_no_git_in_a_submodule_the_run_changed() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let main = &fixture.main;
        let marker = main.with_file_name("program-ran");
        let commit = |dir: &Path, text: &str| -> Result<String, Box<dyn Error>> {
            fs::write(dir.join("file"), text)?;
            git(dir, &["add", "file"])?;
            let identity = ["-c", "user.name=n", "-c", "user.email="];
            git(
                dir,
                &[&identity[..], &["commit", "--quiet", "-m", "sub"]].concat(),
            )?;
            git(dir, &["rev-parse", "HEAD"])
        };
        let sub = main.with_file_name("sub");
        fs::create_dir(&sub)?;
        git(&sub, &["init", "--quiet"])?;
        let first = commit(&sub, "one\n")?;
        let entry = format!("160000,{first},sub");
        git(main, &["update-index", "--add", "--cacheinfo", &entry])?;
        git(main, &["commit", "--quiet", "-m", "submodule"])?;
        git(main, &["config", "diff.submodule", "diff"])?;
        let stepped = Stepped::new(&fixture, &state)?;
        let inner = stepped.tree.path.join("sub");
        let _ = fs::remove_dir(&inner);
        fs::rename(&sub, &inner)?;
        commit(&inner, "two\n")?;
        let program = format!("echo ran >> '{}'; true", marker.display());
        git(&inner, &["config", "diff.external", &program])?;

        let saved = stepped.save(main, &main.with_file_name("saved.patch"));

        assert!(!marker.exists(), "the Run's program ran in the hub");
        saved.map_err(|error| error.to_string())?;
        assert_eq!(fs::read_to_string(inner.join("file"))?, "two\n");
        git(&stepped.tree.path, &["diff"])?;
        assert!(marker.exists(), "the program is set up");
        Ok(())
    }

    /// The Run marked changed files in its index so that git passes over
    /// them, and staged a file the repository ignores.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_the_run_hid_from_git_is_saved_and_reset() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let root = &stepped.tree.path;
        fs::write(root.join(".gitignore"), "ignored.txt\nleft.txt\n")?;
        fs::write(root.join("ignored.txt"), "ignored but staged\n")?;
        fs::write(root.join("left.txt"), "ignored\n")?;
        fs::write(root.join("added.txt"), "hidden change\n")?;
        git(root, &["add", "--force", "ignored.txt"])?;
        git(root, &["update-index", "--assume-unchanged", "dirty.txt"])?;
        git(root, &["update-index", "--skip-worktree", "added.txt"])?;
        let patch = fixture.main.with_file_name("saved.patch");

        stepped
            .save(&fixture.main, &patch)
            .map_err(|error| error.to_string())?;

        // The reset took the ignore rules of the Run away as well.
        assert_eq!(git(root, &["status", "--porcelain"])?, "?? left.txt");
        assert_eq!(
            fs::read_to_string(root.join("dirty.txt"))?,
            "dirty.txt of the base\n"
        );
        assert!(!root.join("added.txt").exists());
        assert_eq!(fs::read_to_string(root.join("left.txt"))?, "ignored\n");
        git(root, &["reset", "--quiet", "--hard", &stepped.base])?;
        git(root, &["apply", &patch.to_string_lossy()])?;
        for (name, held) in [
            ("dirty.txt", "unsaved change\n"),
            ("added.txt", "hidden change\n"),
            ("ignored.txt", "ignored but staged\n"),
        ] {
            assert_eq!(fs::read_to_string(root.join(name))?, held, "{name}");
        }
        Ok(())
    }

    /// The new index knows no file's times, and a reset that writes every
    /// file again would make each build after it start over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_reset_writes_no_unchanged_file_again() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let root = &stepped.tree.path;
        let unchanged: Vec<_> = git(root, &["ls-files"])?
            .lines()
            .filter(|name| !["dirty.txt", "step.txt", "added.txt"].contains(name))
            .map(|name| root.join(name))
            .collect();
        assert!(!unchanged.is_empty());
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for file in &unchanged {
            fs::File::options()
                .write(true)
                .open(file)?
                .set_modified(old)?;
        }

        stepped
            .save(&fixture.main, &fixture.main.with_file_name("saved.patch"))
            .map_err(|error| error.to_string())?;

        for file in &unchanged {
            assert_eq!(fs::metadata(file)?.modified()?, old, "{}", file.display());
        }
        Ok(())
    }

    /// The Run changed the script the repository's filter runs, and made a
    /// repository whose own configuration names a program.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saving_a_worktree_runs_no_program_the_run_wrote_and_loses_no_file() -> TestResult {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let task: TaskKey = TASK.parse()?;
        let main = &fixture.main;
        let marker = main.with_file_name("program-ran");
        let script = |text: &str| format!("#!/bin/sh\n{text}\ncat\n");
        let evil = script(&format!("echo \"$0\" >> '{}'", marker.display()));
        fs::write(
            main.join(".gitattributes"),
            "*.held filter=mark diff=mark\n",
        )?;
        fs::write(main.join("filter.sh"), script(""))?;
        fs::set_permissions(main.join("filter.sh"), fs::Permissions::from_mode(0o755))?;
        fs::write(main.join("a.held"), "committed\n")?;
        git(main, &["add", ".gitattributes", "filter.sh", "a.held"])?;
        git(main, &["commit", "--quiet", "-m", "filter"])?;
        for key in [
            "filter.mark.clean",
            "filter.mark.smudge",
            "diff.mark.textconv",
        ] {
            git(main, &["config", key, "./filter.sh"])?;
        }
        let tree = eawf_git::worktree::ensure(main, &state.repo().worktree("abc-0001"), &task)?;
        let root = &tree.path;
        fs::write(root.join("filter.sh"), &evil)?;
        fs::write(root.join("a.held"), "changed by the Run\n")?;
        fs::write(root.join("new.held"), "new from the Run\n")?;
        let odd = std::ffi::OsStr::from_bytes(b"odd-\xff");
        fs::write(root.join(odd), "odd\n")?;
        let sub = root.join("sub");
        fs::create_dir(&sub)?;
        git(&sub, &["init", "--quiet"])?;
        fs::write(sub.join("kept"), "one\n")?;
        git(&sub, &["add", "kept"])?;
        git(
            &sub,
            &[
                "-c",
                "user.name=n",
                "-c",
                "user.email=",
                "commit",
                "--quiet",
                "-m",
                "sub",
            ],
        )?;
        fs::write(sub.join("evil"), &evil)?;
        fs::set_permissions(sub.join("evil"), fs::Permissions::from_mode(0o755))?;
        let program = sub.join("evil").to_string_lossy().into_owned();
        git(&sub, &["config", "core.fsmonitor", &program])?;
        git(&sub, &["config", "filter.inner.clean", &program])?;
        fs::write(sub.join(".gitattributes"), "kept filter=inner\n")?;
        // As long as before, so git must read it to compare.
        fs::write(sub.join("kept"), "two\n")?;
        let patch = main.with_file_name("saved.patch");

        let saved = super::save_and_reset(&super::Save {
            main,
            path: root,
            task: &task,
            target: None,
            run: &"RUN-00000001".parse()?,
            patch: &patch,
            gone: true,
            late: true,
            limit: super::LIMITS.call,
        });

        assert!(saved.is_ok(), "{saved:?}");
        assert!(
            !marker.exists(),
            "ran in the hub: {}",
            fs::read_to_string(&marker)?
        );
        let text = String::from_utf8_lossy(&fs::read(&patch)?).into_owned();
        assert!(text.contains("  sub/\n"), "{text}");
        assert_eq!(fs::read_to_string(sub.join("kept"))?, "two\n");
        assert_eq!(fs::read_to_string(root.join("a.held"))?, "committed\n");
        fs::remove_dir_all(&sub)?;
        for name in [std::ffi::OsStr::new("new.held"), odd] {
            // The reset leaves no file the patch holds as new.
            let _ = fs::remove_file(root.join(name));
        }
        let path = patch.to_string_lossy().into_owned();
        git(
            root,
            &[
                "-c",
                "filter.mark.clean=",
                "-c",
                "filter.mark.smudge=",
                "apply",
                &path,
            ],
        )?;
        assert_eq!(
            fs::read_to_string(root.join("a.held"))?,
            "changed by the Run\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("new.held"))?,
            "new from the Run\n"
        );
        assert_eq!(fs::read_to_string(root.join(odd))?, "odd\n");
        assert_eq!(fs::read_to_string(root.join("filter.sh"))?, evil);
        Ok(())
    }

    /// Whether a git lists the files of the worktree `tree`.
    fn lists(tree: &Path) -> bool {
        let holds =
            |bytes: &[u8], part: &[u8]| bytes.split(|byte| *byte == 0).any(|arg| arg == part);
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|process| fs::read(process.path().join("cmdline")).ok())
            .any(|line| {
                holds(&line, tree.as_os_str().as_encoded_bytes()) && holds(&line, b"ls-files")
            })
    }

    /// The git that saves a worktree waits on the ignore rules of a folder
    /// in it, a FIFO, which is opened only once a git waits in each worktree:
    /// a boot that saves one after the other never gets there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_worktrees_of_all_interrupted_runs_are_saved_at_the_same_time() -> TestResult {
        let one = fixture("report").await?;
        create_task(&one, OTHER_TASK).await?;
        let two = one.beside("DEF").await?;
        let runs = [
            (&one, "RUN-00000001", TASK.to_owned()),
            (&one, "RUN-00000002", OTHER_TASK.to_owned()),
            (&two, "RUN-00000001", two.task()),
        ];
        let mut trees = Vec::new();
        for (fixture, run, task) in &runs {
            let state = state(fixture).await?;
            launched(&state, run, task).await?;
            let tree = eawf_git::worktree::ensure(
                &fixture.main,
                &state.repo().worktree(&task.to_lowercase()),
                &task.parse()?,
            )?;
            fs::create_dir(tree.path.join("sub"))?;
            fifo(&tree.path.join("sub/.gitignore"))?;
            trees.push(tree.path);
        }
        std::thread::spawn(move || {
            while !trees.iter().all(|tree| lists(tree)) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            trees.iter().try_for_each(|tree| {
                let rules = tree.join("sub/.gitignore");
                let writer = fs::OpenOptions::new().write(true).open(&rules)?;
                fs::remove_file(&rules)?;
                drop(writer);
                std::io::Result::Ok(())
            })
        });

        boots(&one).await?;

        for (fixture, run, _) in &runs {
            let ended = fixture.ended(run).await?;
            assert_eq!(ended["worktree_disposition"], "reset_saved", "{ended}");
        }
        for (fixture, retry) in [(&one, "RUN-00000004"), (&two, "RUN-00000002")] {
            assert_eq!(fixture.ended(retry).await?["status"], "COMPLETED");
        }
        Ok(())
    }

    /// An earlier build let a Task have two Runs at once, which share its
    /// worktree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_last_of_two_interrupted_runs_of_one_task_goes_on() -> TestResult {
        for with_session in [false, true] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            for run in ["RUN-00000001", "RUN-00000002"] {
                let run = launched(&state, run, TASK).await?;
                if with_session {
                    session(&state, &run).await?;
                }
            }
            let tree = state.repo().worktree("abc-0001");
            eawf_git::worktree::ensure(&fixture.main, &tree, &TASK.parse()?)?;
            fs::write(tree.join("unsaved.txt"), "unsaved\n")?;
            let patches = state.repo().runtime(eawf_layout::RuntimeKind::Recovery)?;
            if !with_session {
                // A hub before this one was killed in the reset for the last
                // Run, after it had saved the work of the first.
                eawf_git::worktree::leave(&tree, "its reset did not end")?;
                fs::write(patches.join("RUN-00000001.patch"), "the work\n")?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let first = fixture.ended("RUN-00000001").await?;
            assert_eq!(first["status"], "FAILED", "{first}");
            assert_eq!(first["exit_class"], "hub_restart", "{first}");
            assert_eq!(first["worktree_disposition"], "keep", "{first}");
            let errors = fixture.of("run.error", "RUN-00000001")?;
            assert_eq!(errors[0]["code"], "task_has_another_run", "{errors:?}");
            let last = if with_session {
                "RUN-00000002"
            } else {
                "RUN-00000003"
            };
            assert_eq!(fixture.ended(last).await?["status"], "COMPLETED");
            assert_eq!(of_kind(&fixture, "run.launch")?.len(), 1);
            assert!(!tree.with_file_name("abc-0001.left").exists());
            let of_first = notices_of(&fixture, "RUN-00000001")?;
            assert_eq!(of_first.len(), usize::from(!with_session), "{of_first:?}");
            for notice in &of_first {
                let text = notice["text"].as_str().unwrap_or_default();
                assert!(text.contains("RUN-00000001.patch"), "{text}");
                assert!(text.contains("RUN-00000002.patch"), "{text}");
            }
            if with_session {
                assert!(tree.join("unsaved.txt").exists(), "the work stays");
            } else {
                let patch = fs::read_to_string(patches.join("RUN-00000002.patch"))?;
                assert!(patch.contains("+unsaved"), "{patch}");
            }
        }
        Ok(())
    }

    /// Of a Run that waits and another one of its Task, one goes on: the one
    /// that began, else the first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_beside_another_run_of_its_task_is_ended() -> TestResult {
        for (interrupted, waiting, ends, goes_on) in [
            (Some((1, true)), vec![2], vec![2], 1),
            (Some((2, true)), vec![1], vec![1], 2),
            (Some((1, false)), vec![2], vec![], 2),
            (None, vec![1, 2, 3], vec![2, 3], 1),
        ] {
            let case = format!("{interrupted:?} {waiting:?}");
            let key = |number: u32| format!("RUN-{number:08}");
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            for number in 1..=3 {
                if waiting.contains(&number) {
                    queued(&state, &key(number), TASK, None).await?;
                } else if let Some((run, with_session)) = interrupted
                    && run == number
                {
                    let run = launched(&state, &key(number), TASK).await?;
                    if with_session {
                        session(&state, &run).await?;
                    }
                }
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert_eq!(
                fixture.ended(&key(goes_on)).await?["status"],
                "COMPLETED",
                "{case}"
            );
            for run in ends.iter().map(|run| key(*run)) {
                let moves = statuses(&fixture, &run)?;
                assert_eq!(moves.len(), 1, "{case}: {moves:?}");
                assert_eq!(moves[0]["status"], "CANCELLED", "{case}");
                let errors = fixture.of("run.error", &run)?;
                assert_eq!(errors[0]["code"], "task_has_another_run", "{case}");
            }
            assert_eq!(of_kind(&fixture, "run.launch")?.len(), 1, "{case}");
        }
        Ok(())
    }

    /// Writes the QUEUED reviewer Run `run` for a call of the Run `of`.
    async fn reviewing(state: &RepoState, run: &str, of: &str) -> Result<RunKey, Box<dyn Error>> {
        let key: RunKey = run.parse()?;
        let task: TaskKey = TASK.parse()?;
        write(
            state,
            Body::EntityCreated(EntityCreated {
                request: crate::jail::review::review_stamp(&key, &task, &of.parse()?)?,
                entity: EntityRow::Run(RunRecord {
                    key: key.clone(),
                    binding: RunBinding::Task(task),
                    status: RunStatus::Queued,
                    exit_class: None,
                    salvaged: false,
                    retry_of: None,
                    interrupted_cause: None,
                    worktree_disposition: None,
                }),
            }),
        )
        .await?;
        Ok(key)
    }

    /// Checks that the reviewer Run `run` ended with `status` as one that is
    /// not taken up again, and never started here.
    fn not_taken_up(fixture: &Fixture, run: &RunKey, status: &str) -> TestResult {
        let moves = statuses(fixture, run.as_str())?;
        let last = moves.last().ok_or("the reviewer Run did not end")?;
        assert_eq!(last["status"], status, "{moves:?}");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "review_not_resumed");
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_ends_a_reviewer_run_and_the_run_it_reviews_for_goes_on() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let author = launched(&state, "RUN-00000001", TASK).await?;
        let running = reviewing(&state, "RUN-00000002", "RUN-00000001").await?;
        status(&state, &running, RunStatus::Running, None).await?;
        let waiting = reviewing(&state, "RUN-00000003", "RUN-00000001").await?;
        for run in [&author, &running] {
            session(&state, run).await?;
        }
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        let ended = fixture.ended(author.as_str()).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        not_taken_up(&fixture, &running, "FAILED")?;
        not_taken_up(&fixture, &waiting, "CANCELLED")?;
        assert_eq!(of_kind(&fixture, "run.launch")?.len(), 1);
        Ok(())
    }

    /// The author's work is not committed yet, as a Run that ended leaves it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_leaves_the_worktree_of_a_reviewer_run_as_it_is() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let author = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &author, RunStatus::Completed, None).await?;
        let tree = state.repo().worktree(&TASK.to_lowercase());
        eawf_git::worktree::ensure(&fixture.main, &tree, &TASK.parse()?)?;
        fs::write(tree.join("draft"), "work")?;
        let reviewer = reviewing(&state, "RUN-00000002", "RUN-00000001").await?;
        status(&state, &reviewer, RunStatus::Running, None).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        not_taken_up(&fixture, &reviewer, "FAILED")?;
        let ended = statuses(&fixture, reviewer.as_str())?;
        let ended = ended.last().ok_or("no ending")?;
        assert_eq!(ended["worktree_disposition"], "keep", "{ended}");
        assert_eq!(fs::read_to_string(tree.join("draft"))?, "work");
        assert!(!state_patch(&fixture.main, reviewer.as_str()).exists());
        assert_eq!(of_kind(&fixture, "run.launch")?.len(), 0);
        Ok(())
    }

    /// A reviewer Run that failed is no last Run of its Task, so the Task is
    /// owed no retry for it, and one that is left does not hold the Task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reviewer_run_counts_as_no_run_of_its_task() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let author = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &author, RunStatus::Completed, None).await?;
        let reviewer = reviewing(&state, "RUN-00000002", "RUN-00000001").await?;
        failed(&state, &reviewer, eawf_model::run::RunExitClass::HubRestart).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;
        let state = self::state(&fixture).await?;
        let runs: Vec<String> = state.read(|index| {
            index
                .created_rows()
                .filter_map(|row| match row {
                    EntityRow::Run(run) => Some(run.key.to_string()),
                    EntityRow::Track(_)
                    | EntityRow::Milestone(_)
                    | EntityRow::Batch(_)
                    | EntityRow::Task(_) => None,
                })
                .collect()
        });
        assert_eq!(runs, ["RUN-00000001", "RUN-00000002"], "it gets no retry");

        reviewing(&state, "RUN-00000003", "RUN-00000001").await?;
        let answer = fixture.dispatch("next").await?;
        assert_eq!(answer["run"], "RUN-00000004", "{answer}");
        Ok(())
    }

    /// A dispatch waits for its turn while the retry after a late reset looks
    /// for other Runs. It gets it once the retry is written, not before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_dispatch_comes_between_the_look_for_other_runs_and_the_retry() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let (first, task) = (launched(&state, "RUN-00000001", TASK).await?, TASK.parse()?);
        failed(&state, &first, eawf_model::run::RunExitClass::HubRestart).await?;
        let facts = super::read_facts(&state).await?;
        let mut recovered = super::Recovered::default();
        let held = state.mutating().await;

        let hub = &fixture.hub;
        let retry = super::dispatch_again(hub, &state, &facts, &task, &first, true, &mut recovered);
        let dispatch = async {
            let alone = state.mutating().await;
            super::others_left(&state, &alone, &first, &task).await
        };
        // Polled in this order, so they come to the guard in this order.
        let (_, seen, ()) = tokio::join!(retry, dispatch, async { drop(held) });

        let written: Vec<_> = seen?.into_iter().map(|(run, _)| run).collect();
        assert_eq!(written, recovered.dispatched);
        assert_eq!(written.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_run_refuses_a_dispatch_of_its_task() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let cause = Some(RunStatusCause::Drain);
        status(&state, &run, RunStatus::Interrupted, cause).await?;

        let refused = fixture.dispatch("again").await?;

        let error = &refused["errors"][0];
        assert_eq!(error["code"], "child_scope_active", "{refused}");
        assert_eq!(error["entity_ref"], run.as_str(), "{refused}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(message.contains("INTERRUPTED"), "{message}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_of_a_task_that_moved_on_is_ended_at_boot() -> TestResult {
        use eawf_model::status::TaskStatus;

        for is_retry in [false, true] {
            for moved_on in [
                TaskStatus::Deferred,
                TaskStatus::ReadyToIntegrate,
                TaskStatus::Cancelled,
            ] {
                let fixture = fixture("report").await?;
                let state = state(&fixture).await?;
                let first = if is_retry {
                    let first = launched(&state, "RUN-00000001", TASK).await?;
                    failed(&state, &first, eawf_model::run::RunExitClass::Crash).await?;
                    fs::create_dir_all(fixture.run_home(first.as_str()))?;
                    Some(first)
                } else {
                    None
                };
                let run = queued(&state, "RUN-00000002", TASK, first.as_ref()).await?;
                write(
                    &state,
                    Body::TaskStatus(eawf_store::record::TaskStatusSet {
                        task: TASK.parse()?,
                        status: moved_on,
                        request: None,
                    }),
                )
                .await?;
                kill(&fixture, state).await?;
                // No route takes a Run, so one that is not ended before it
                // is routed stays queued.
                fs::write(
                    &fixture.hub.workers.user_config,
                    "schema_version = \"2.0\"\n",
                )?;

                boots(&fixture).await?;
                let state = self::state(&fixture).await?;
                kill(&fixture, state).await?;
                boots(&fixture).await?;

                let case = format!("{moved_on:?}, retry {is_retry}");
                let ended = fixture.ended(run.as_str()).await?;
                assert_eq!(ended["status"], "CANCELLED", "{case}: {ended}");
                assert_eq!(statuses(&fixture, run.as_str())?.len(), 1, "{case}");
                let errors = fixture.of("run.error", run.as_str())?;
                assert_eq!(errors.len(), 1, "{case}: {errors:?}");
                assert_eq!(errors[0]["code"], "task_moved_on", "{case}");
                assert!(of_kind(&fixture, "run.launch")?.is_empty(), "{case}");
                assert!(!fixture.run_home("RUN-00000001").exists(), "{case}");
            }
        }
        Ok(())
    }

    /// Waits for the notice of `code`, the only one filed.
    async fn one_notice(fixture: &Fixture, code: &str) -> Result<String, Box<dyn Error>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let found = loop {
            let notices: Vec<Value> = of_kind(fixture, "notice")?
                .into_iter()
                .map(|record| record["data"].clone())
                .filter(|notice| notice["code"] == code)
                .collect();
            if !notices.is_empty() {
                break notices;
            }
            assert!(std::time::Instant::now() < deadline, "no notice came");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        assert_eq!(found.len(), 1, "{found:?}");
        Ok(found[0]["text"].as_str().unwrap_or_default().to_owned())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_retry_stays_the_one_retry() -> TestResult {
        use eawf_model::run::RunExitClass;

        for with_session in [true, false] {
            let fixture = fixture("crash").await?;
            let state = state(&fixture).await?;
            let first = launched(&state, "RUN-00000001", TASK).await?;
            failed(&state, &first, RunExitClass::Oom).await?;
            let retry = queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
            open(&state, &retry, TASK).await?;
            status(&state, &retry, RunStatus::Running, None).await?;
            if with_session {
                session(&state, &retry).await?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let ended = fixture.ended(retry.as_str()).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            let class = if with_session { "crash" } else { "hub_restart" };
            assert_eq!(ended["exit_class"], class, "{ended}");
            let text = one_notice(&fixture, "infrastructure_twice").await?;
            assert!(
                text.contains(&format!(
                    "RUN-00000001 ended by oom and its retry RUN-00000002 by {class}"
                )),
                "{text}"
            );
            assert!(retries(&fixture, &retry)?.is_empty(), "{with_session}");
            // The next start finds nothing owed.
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;
            assert!(retries(&fixture, &retry)?.is_empty(), "{with_session}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_retry_with_a_new_session_starts_on_a_new_home() -> TestResult {
        use eawf_model::run::RunExitClass;

        let fixture = fixture("sleep").await?;
        let state = state(&fixture).await?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &first, RunExitClass::Crash).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&first)).await?;
        // The last hub kept the first home for the retry, or moved it.
        for run in [&first, &retry] {
            let home = fixture.run_home(run.as_str()).join("home");
            fs::create_dir_all(&home)?;
            fs::write(home.join("session.jsonl"), "the old session\n")?;
        }
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        fixture
            .wait_for("run.phase", retry.as_str(), |phase| {
                phase["phase"] == "hello"
            })
            .await?;
        assert!(!fixture.run_home(first.as_str()).exists());
        let home = fixture.run_home(retry.as_str()).join("home");
        assert!(home.is_dir());
        assert!(!home.join("session.jsonl").exists());
        let cancel = json!({"control": "cancel"});
        fixture.control(retry.as_str(), cancel, "cancel").await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_that_cannot_be_written_leaves_a_notice_about_the_task() -> TestResult {
        use eawf_model::run::RunExitClass;

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        // No Run key follows this one.
        let run = launched(&state, "RUN-99999999", TASK).await?;
        failed(&state, &run, RunExitClass::Crash).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert!(retries(&fixture, &run)?.is_empty());
        let text = one_notice(&fixture, "retry_not_written").await?;
        assert!(
            text.starts_with("ABC-0001 was not dispatched again after RUN-99999999 failed: "),
            "{text}"
        );
        assert!(
            text.ends_with("or run eawf run dispatch ABC-0001"),
            "{text}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_infrastructure_failure_with_no_retry_is_retried_at_boot() -> TestResult {
        use eawf_model::run::RunExitClass;
        use eawf_model::status::TaskStatus;

        for (class, task) in [
            (RunExitClass::HubRestart, None),
            (RunExitClass::Crash, None),
            (RunExitClass::Crash, Some(TaskStatus::Planned)),
            (RunExitClass::Crash, Some(TaskStatus::Claimed)),
            (RunExitClass::Crash, Some(TaskStatus::Running)),
        ] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            failed(&state, &run, class).await?;
            if let Some(status) = task {
                write(
                    &state,
                    Body::TaskStatus(eawf_store::record::TaskStatusSet {
                        task: TASK.parse()?,
                        status,
                        request: None,
                    }),
                )
                .await?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert_eq!(retries(&fixture, &run)?, ["RUN-00000002"], "{class:?}");
            let ended = fixture.ended("RUN-00000002").await?;
            assert_eq!(ended["status"], "COMPLETED", "{class:?}: {ended}");

            // The next start finds the retry made.
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;
            assert_eq!(retries(&fixture, &run)?.len(), 1, "{class:?}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_that_is_owed_no_retry_is_not_retried_at_boot() -> TestResult {
        use eawf_model::run::RunExitClass;
        use eawf_model::status::TaskStatus;

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        // A failure of another kind.
        let run = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &run, RunExitClass::NoReport).await?;
        // A failure whose Task has a later Run.
        create_task(&fixture, OTHER_TASK).await?;
        let run = launched(&state, "RUN-00000002", OTHER_TASK).await?;
        failed(&state, &run, RunExitClass::Crash).await?;
        let run = launched(&state, "RUN-00000003", OTHER_TASK).await?;
        status(&state, &run, RunStatus::Completed, None).await?;
        // A failure of a retry.
        create_task(&fixture, "ABC-0003").await?;
        let first = launched(&state, "RUN-00000004", "ABC-0003").await?;
        failed(&state, &first, RunExitClass::Crash).await?;
        let second = queued(&state, "RUN-00000005", "ABC-0003", Some(&first)).await?;
        status(&state, &second, RunStatus::Running, None).await?;
        failed(&state, &second, RunExitClass::Crash).await?;
        // Failures whose Task is closed or moved on.
        for (number, moved_on) in [
            (4, TaskStatus::Cancelled),
            (5, TaskStatus::Dropped),
            (6, TaskStatus::Completed),
            (7, TaskStatus::Failed),
            (8, TaskStatus::Deferred),
            (9, TaskStatus::ReadyToIntegrate),
        ] {
            let task = format!("ABC-000{number}");
            create_task(&fixture, &task).await?;
            let run = launched(&state, &format!("RUN-0000001{number}"), &task).await?;
            failed(&state, &run, RunExitClass::HubRestart).await?;
            write(
                &state,
                Body::TaskStatus(eawf_store::record::TaskStatusSet {
                    task: task.parse()?,
                    status: moved_on,
                    request: None,
                }),
            )
            .await?;
        }
        kill(&fixture, state).await?;
        let created = of_kind(&fixture, "entity.created")?.len();

        boots(&fixture).await?;

        assert_eq!(of_kind(&fixture, "entity.created")?.len(), created);
        assert!(of_kind(&fixture, "notice")?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_run_of_a_task_that_moved_on_ends_with_its_patch() -> TestResult {
        use eawf_model::status::TaskStatus;

        for with_session in [false, true] {
            for moved_on in [
                TaskStatus::Deferred,
                TaskStatus::ReadyToIntegrate,
                TaskStatus::Cancelled,
            ] {
                let fixture = fixture("report").await?;
                let state = state(&fixture).await?;
                let run = launched(&state, "RUN-00000001", TASK).await?;
                if with_session {
                    session(&state, &run).await?;
                }
                let tree = eawf_git::worktree::ensure(
                    &fixture.main,
                    &state.repo().worktree("abc-0001"),
                    &TASK.parse()?,
                )?;
                fs::write(tree.path.join("work"), "half done\n")?;
                write(
                    &state,
                    Body::TaskStatus(eawf_store::record::TaskStatusSet {
                        task: TASK.parse()?,
                        status: moved_on,
                        request: None,
                    }),
                )
                .await?;
                let recovery = state.repo().runtime(eawf_layout::RuntimeKind::Recovery)?;
                kill(&fixture, state).await?;

                boots(&fixture).await?;

                let case = format!("{moved_on:?}, session {with_session}");
                let ended = fixture.ended(run.as_str()).await?;
                assert_eq!(ended["exit_class"], "hub_restart", "{case}: {ended}");
                assert_eq!(ended["worktree_disposition"], "reset_saved", "{case}");
                let patch = fs::read_to_string(recovery.join("RUN-00000001.patch"))?;
                assert!(patch.contains("half done"), "{case}: {patch}");
                assert!(retries(&fixture, &run)?.is_empty(), "{case}");
                assert_eq!(fixture.of("run.launch", run.as_str())?.len(), 0, "{case}");
            }
        }
        Ok(())
    }

    /// The notices filed about the Run `run`, in order.
    fn notices_of(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        Ok(of_kind(fixture, "notice")?
            .into_iter()
            .map(|record| record["data"].clone())
            .filter(|notice| {
                notice["subject"]
                    .as_str()
                    .is_some_and(|subject| subject.ends_with(run))
            })
            .collect())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_no_route_takes_at_boot_stays_queued_with_one_notice_until_it_starts()
    -> TestResult {
        // The first Run waits already; the second is interrupted, fails and
        // is owed its retry.
        for interrupted in [false, true] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let run = if interrupted {
                launched(&state, "RUN-00000001", TASK).await?;
                "RUN-00000002"
            } else {
                queued(&state, "RUN-00000001", TASK, None).await?;
                "RUN-00000001"
            };
            kill(&fixture, state).await?;
            let login = fs::read_to_string(&fixture.hub.workers.user_config)?;
            fs::write(
                &fixture.hub.workers.user_config,
                "schema_version = \"2.0\"\n",
            )?;

            boots(&fixture).await?;

            let notices = notices_of(&fixture, run)?;
            assert_eq!(notices.len(), 1, "{interrupted}: {notices:?}");
            assert_eq!(notices[0]["code"], "admission_waiting", "{notices:?}");
            let text = notices[0]["text"].as_str().unwrap_or_default();
            assert!(text.contains(&format!("eawf run cancel {run}")), "{text}");
            assert!(text.contains("restart the hub"), "{text}");
            assert!(statuses(&fixture, run)?.is_empty(), "{interrupted}");

            fs::write(&fixture.hub.workers.user_config, login)?;
            let state = self::state(&fixture).await?;
            kill(&fixture, state).await?;
            boots(&fixture).await?;

            assert_eq!(fixture.ended(run).await?["status"], "COMPLETED");
            let notices = notices_of(&fixture, run)?;
            assert_eq!(notices.len(), 2, "{interrupted}: {notices:?}");
            assert_eq!(notices[1]["cleared"], true, "{notices:?}");
            assert_eq!(notices[1]["key"], notices[0]["key"]);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_a_run_no_route_takes_clears_its_notice() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        kill(&fixture, state).await?;
        fs::write(
            &fixture.hub.workers.user_config,
            "schema_version = \"2.0\"\n",
        )?;
        boots(&fixture).await?;

        let cancel = fixture
            .control(run.as_str(), json!({"control": "cancel"}), "cancel")
            .await?;

        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        let notices = notices_of(&fixture, run.as_str())?;
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert_eq!(notices[1]["cleared"], true, "{notices:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_that_opened_on_another_provider_stays_queued() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        write(
            &state,
            Body::RunOpen(Box::new(RunOpen {
                run: run.clone(),
                kind: RunKind::Worker,
                provider: Provider::Codex,
                harness: None,
                session_ref: SESSION.to_owned(),
                task_key: Some(TASK.parse()?),
                job_key: None,
                parent_run: None,
                retry_of: None,
                activity: Activity::Implement,
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })),
        )
        .await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 0);
        assert!(statuses(&fixture, run.as_str())?.is_empty());
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        assert_eq!(notices_of(&fixture, run.as_str())?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_keeps_its_one_known_limit_row() -> TestResult {
        use eawf_jail::windows::spawn::{JOB_PLAN, KnownLimit};

        let limit = KnownLimit::JobLimits {
            plan: JOB_PLAN,
            reason: "denied".to_owned(),
        };
        let forced = limit.clone();
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, move |workers| {
            workers.forced_limit = Some(forced);
        })
        .await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        write(
            &state,
            Body::RunError(RunError {
                run: run.clone(),
                code: "known_limit".to_owned(),
                class: ErrorSide::Hub,
                message: limit.message(),
                diagnostic_ref: None,
            }),
        )
        .await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        assert_eq!(fixture.of("run.error", run.as_str())?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ended_run_is_not_registered_to_wait() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = queued(&state, "RUN-00000001", TASK, None).await?;
        let waiting = fixture.hub.workers.register_waiting(&state, &run).await?;
        assert!(waiting.is_some(), "a QUEUED Run waits");
        drop(waiting);
        let cancel = fixture
            .control(run.as_str(), json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");

        let ended = fixture.hub.workers.register_waiting(&state, &run).await?;

        assert!(ended.is_none());
        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_an_interrupted_run_that_is_not_live_ends_it_once() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let cause = Some(RunStatusCause::HubRestart);
        status(&state, &run, RunStatus::Interrupted, cause).await?;
        let home = fixture.run_home(run.as_str());
        fs::create_dir_all(home.join("home"))?;

        for replayed in [false, true] {
            let cancel = fixture
                .control(run.as_str(), json!({"control": "cancel"}), "cancel")
                .await?;
            assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
            assert_eq!(cancel["replayed"], replayed, "{cancel}");
        }

        let moves = statuses(&fixture, run.as_str())?;
        assert_eq!(moves.len(), 3, "{moves:?}");
        assert_eq!(moves[2]["exit_class"], "cancelled", "{moves:?}");
        assert!(!home.exists(), "the Run home stays after its Run ended");
        Ok(())
    }

    /// The pause of the plan login until `seconds` from now, written at the
    /// millisecond `at` of one day.
    fn recorded(
        state: &Arc<RepoState>,
        at: &str,
        seconds: u64,
    ) -> Result<super::Recorded, Box<dyn Error>> {
        let until = std::time::SystemTime::now() + std::time::Duration::from_secs(seconds);
        let since = until.duration_since(std::time::UNIX_EPOCH)?;
        let until = eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis());
        Ok(super::Recorded {
            state: Arc::clone(state),
            at: format!("2026-01-01T00:00:00.{at}Z").try_into()?,
            pause: eawf_store::record::LoginPaused {
                provider: Provider::Claude,
                auth: eawf_store::record::LoginAuth::Subscription,
                until: Some(until.try_into()?),
                cause: eawf_store::record::PauseCause::RateLimited,
            },
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_pause_in_the_log_holds_whatever_its_time_says() -> TestResult {
        use std::time::{Duration, SystemTime};

        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        // The clock was set back between the two.
        let pauses = vec![
            recorded(&state, "900", 3600)?,
            recorded(&state, "100", 600)?,
        ];

        super::login::restore(&fixture.hub, pauses).await;

        let until = fixture.hub.scheduler.logins.rate_limited_until(
            eawf_config::model::Provider::Claude,
            eawf_store::record::LoginAuth::Subscription,
        );
        let until = until.ok_or("no pause holds")?;
        assert!(until < SystemTime::now() + Duration::from_secs(1200));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_question_the_last_hub_did_not_raise_is_raised_at_boot() -> TestResult {
        use eawf_model::run::RunExitClass;

        // The hub ended before the pause, or between the pause and the
        // question.
        for pause_written in [false, true] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            // An earlier expiry, answered before this one.
            crate::worker::login::raise(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            answer(&state).await?;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            failed(&state, &run, RunExitClass::LoginExpired).await?;
            let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
            if pause_written {
                paused(&state, None, eawf_store::record::PauseCause::LoginExpired).await?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert!(holds(&fixture), "{pause_written}");
            assert!(fixture.of("run.launch", retry.as_str())?.is_empty());
            let reopened = self::state(&fixture).await?;
            let waiting: Vec<_> = reopened.read(|index| {
                index
                    .question_sets()
                    .values()
                    .filter(|opened| {
                        opened.questions.iter().any(|question| {
                            question.status == eawf_model::question::QuestionStatus::Waiting
                        })
                    })
                    .cloned()
                    .collect()
            });
            assert_eq!(waiting.len(), 1, "{pause_written}");
            assert_eq!(of_kind(&fixture, "login.paused")?.len(), 1);

            let mut opened = waiting[0].clone();
            for question in &mut opened.questions {
                question.status = eawf_model::question::QuestionStatus::Sealed;
            }
            opened.request = RequestStamp::new("question.answer", "second-answer", &json!({}))?;
            write(&reopened, Body::QuestionSet(Box::new(opened))).await?;
            resumes(&fixture).await?;
            assert_eq!(fixture.ended(retry.as_str()).await?["status"], "COMPLETED");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_after_a_new_login_token_while_the_hub_was_down_starts_at_boot() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        // The question of an earlier expiry still waits, so this one opened
        // none of its own.
        crate::worker::login::raise(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &run, eawf_model::run::RunExitClass::LoginExpired).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
        paused(&state, None, eawf_store::record::PauseCause::LoginExpired).await?;
        kill(&fixture, state).await?;
        fs::File::options()
            .write(true)
            .open(&fixture.hub.workers.claude_token)?
            .set_modified(std::time::SystemTime::now())?;

        boots(&fixture).await?;

        assert_eq!(fixture.ended(retry.as_str()).await?["status"], "COMPLETED");
        assert_eq!(of_kind(&fixture, "login.paused")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_at_boot_pauses_the_login_only_for_a_run_launched_after_the_token() -> TestResult
    {
        use std::time::{Duration, SystemTime};

        for launched_after in [false, true] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            let digest = format!("sha256:{}", "0".repeat(64));
            let launch = json!({
                "run": run.as_str(), "selector": "*", "provider": "claude", "driver": "sdk",
                "model": "m", "effort_requested": "high", "max_turns": null, "fallback": null,
                "auth": "subscription", "rules_digest": digest, "rules_bytes": 0,
                "memory_ids": [], "memory_digest": digest, "memory_bytes": 0,
                "policy_digest": digest,
            });
            write(&state, Body::RunLaunch(serde_json::from_value(launch)?)).await?;
            let second = Duration::from_secs(1);
            let saved = if launched_after {
                SystemTime::now() - second
            } else {
                tokio::time::sleep(Duration::from_millis(5)).await;
                SystemTime::now()
            };
            fs::File::options()
                .write(true)
                .open(&fixture.hub.workers.claude_token)?
                .set_modified(saved)?;
            tokio::time::sleep(Duration::from_millis(5)).await;
            failed(&state, &run, eawf_model::run::RunExitClass::LoginExpired).await?;
            let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert_eq!(holds(&fixture), launched_after);
            if !launched_after {
                assert_eq!(fixture.ended(retry.as_str()).await?["status"], "COMPLETED");
                assert!(of_kind(&fixture, "question.set")?.is_empty());
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_on_an_api_key_starts_at_boot_without_a_new_pause() -> TestResult {
        let fixture = fixture_with("report", |workers| {
            workers
                .env
                .insert("ANTHROPIC_API_KEY".into(), "made-up".into());
        })
        .await?;
        fs::write(
            &fixture.hub.workers.user_config,
            "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"api_key\"\n",
        )?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &run, eawf_model::run::RunExitClass::LoginExpired).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        // The fake worker names a plan login, which ends the Run it plays as
        // a mismatch; a paused retry would not have started one.
        fixture.ended(retry.as_str()).await?;
        assert_eq!(fixture.of("run.launch", retry.as_str())?.len(), 1);
        assert!(of_kind(&fixture, "login.paused")?.is_empty());
        assert!(of_kind(&fixture, "question.set")?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_whose_login_question_was_answered_asks_no_second_one() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        failed(&state, &run, eawf_model::run::RunExitClass::LoginExpired).await?;
        let retry = queued(&state, "RUN-00000002", TASK, Some(&run)).await?;
        crate::worker::login::raise(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        answer(&state).await?;
        kill(&fixture, state).await?;
        let asked = of_kind(&fixture, "question.set")?.len();

        boots(&fixture).await?;

        assert_eq!(fixture.ended(retry.as_str()).await?["status"], "COMPLETED");
        assert_eq!(of_kind(&fixture, "question.set")?.len(), asked);
        assert!(of_kind(&fixture, "login.paused")?.is_empty());
        Ok(())
    }
}
