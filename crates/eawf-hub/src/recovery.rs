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
//!
//! A Task of a Batch goes on from its own last step. A Run whose report is
//! stored is COMPLETED and gets no more worker turns: its commit and its
//! gates run again without a worker, after the boot, and its Task moves as
//! they say. A Run that cannot resume leaves its Task PLANNED, and the next
//! packet names the patch of its work. A Run that may still have a process is
//! left INTERRUPTED with a notice, as a second worker beside it would write
//! the same worktree. Each repair writes only the records that are missing, so
//! one that is stopped is taken up again at the next start.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead as _, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_git::worktree::{PATCH, Strays, TaskWorktree, WorktreeError};
use eawf_git::{GitError, Hold};
use eawf_layout::RuntimeKind;
use eawf_model::error::DomainError;
use eawf_model::keys::{BatchKey, ProjectCode, RunKey, TaskKey};
use eawf_model::run::{ExitPolicy, RunBinding, RunExitClass, RunRecord, WorktreeDisposition};
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, Lifecycle as _, MilestoneStatus, RunStatus, TaskStatus,
};
use eawf_model::urn::Urn;
use eawf_model::worker::AgentReport;
use eawf_platform::replace::{sync_names, write_private};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use tokio::task::{JoinHandle, JoinSet};

use eawf_store::record::{
    BatchStep, BatchStepDone, Body, CommitIntent, DispatchedRef, EntityRow, ErrorSide, Kind,
    LoginPaused, Notice, ObjectId, Payload, ReportedRef, RunError, RunReport, RunStatusCause,
    RunStatusSet, UtcMillis,
};

use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded, is_terminal};
use crate::jail::commit::CommitError;
use crate::jail::gates::{self, GATE_LIMIT, GateError, Proof};
use crate::jail::review;
use crate::journal::{self, Continuation};
use crate::notice::{self, Cause};
use crate::ops::dispatch::{NoStart, run_status, runs_of};
use crate::ops::effect;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::scheduler::fix::{self, LAND_CONFLICT, REPORT_UNREADABLE};
use crate::scheduler::login::{self, Recorded};
use crate::scheduler::queue;
use crate::server::Hub;
use crate::worker::exit;
use crate::worker::packet::{Lost, PATCH_MAX};
use crate::worker::supervise::{
    Left, MEMORY_MAX_BYTES, Retry, Start, commit_ended, delivers, gate_settings, hook_output,
    stored_verdict,
};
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
    /// The Tasks of a Batch that are PLANNED again, as their Run was lost
    /// with the hub.
    pub planned: Vec<TaskKey>,
    /// The Tasks of a Batch whose worker is done and whose commit or gates
    /// still run, which the boot does not wait for.
    pub finishing: Vec<TaskKey>,
    /// The interrupted Runs of a Batch that may still have a process, left as
    /// they are.
    pub in_doubt: Vec<RunKey>,
    /// Where each Batch loop not landed continues.
    pub continuations: Vec<Continuation>,
}

/// Recovers every repository of `hub`'s registry whose log names a Run or a
/// submitted plan, after it removed the Run homes no Run reads any more and
/// took up the login pauses of all of them; the plans come last. The
/// repositories recover at the same time, as the hub serves no request
/// before the last one is done. A repository that cannot be opened or
/// recovered is logged and left for its first request, which serves it as
/// before; what its plans are owed is done once it opens, as [`open_later`]
/// says.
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
                tokio::spawn(open_later(Arc::downgrade(hub), entry.main_root));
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
                not_recovered(hub, &state, &error.to_string()).await;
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
                    planned = recovered.planned.len(),
                    finishing = recovered.finishing.len(),
                    in_doubt = recovered.in_doubt.len(),
                    "recovered"
                ),
                Err(error) => {
                    tracing::error!(project = project.as_str(), %error, "recovery failed");
                    not_recovered(&hub, &state, &error.to_string()).await;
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

/// How long what a start could not do waits before it is tried again.
const AGAIN: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};

/// The longest wait between two tries to open a repository.
const OPEN_AGAIN_MAX: Duration = Duration::from_secs(10 * 60);

/// Opens the repository at `root`, which did not open when the hub started,
/// as soon as it can be, then does what its plans are owed: an approved plan
/// is applied or leaves its notice. Its Runs are left for the next start of
/// the hub, as requests may have started others by now, and a notice says so.
/// It ends with the hub.
async fn open_later(hub: Weak<Hub>, root: PathBuf) {
    let mut wait = AGAIN;
    loop {
        {
            let Some(hub) = hub.upgrade().filter(|hub| !hub.repos.is_draining()) else {
                return;
            };
            if let Ok(state) = crate::resolve::repo_for(&hub, &root).await {
                not_recovered(&hub, &state, "its repository did not open").await;
                effect::at_boot(&hub, &state).await;
                hub.workers.loops.follow(&state);
                return;
            }
        }
        tokio::time::sleep(wait).await;
        wait = OPEN_AGAIN_MAX.min(wait * 2);
    }
}

/// Files the notice that what an earlier hub left in `state` was not
/// recovered, for the reason `why`, when a Run or a Task there waits for that.
/// One that cannot be filed is logged.
async fn not_recovered(hub: &Hub, state: &RepoState, why: &str) {
    let project = state.project();
    // A dispatch writes its Run and makes it live under this guard.
    let alone = state.mutating().await;
    let waits = match state.load_runs_locked(&alone).await {
        Ok(runs) => state.read(|index| {
            let is_left = |run: &RunKey| !hub.workers.is_live(project, run);
            index.runs(runs).any(|(run, status)| {
                !is_terminal(status) && run.parse().is_ok_and(|run| is_left(&run))
            }) || unfinished(index, runs)
                .iter()
                .any(|one| one.last.as_ref().is_none_or(|(run, _)| is_left(run)))
        }),
        // What cannot be read may hold some.
        Err(_) => true,
    };
    if !waits {
        return;
    }
    let text = format!(
        "{project} was not recovered when the hub started: {why}. What an earlier hub left at work there waits until you run eawf hub restart"
    );
    if let Err(error) = notice::file(state, Cause::NotRecovered, None, text).await {
        tracing::error!(project = project.as_str(), %error, "the notice was not filed");
    }
}

/// The Tasks whose work recovery finishes after the boot, by project and key:
/// a dispatch may take none of them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Recovering(Arc<Mutex<BTreeSet<(String, String)>>>);

impl Recovering {
    /// Holds `task` of the repository `project` until what this returns is
    /// dropped.
    fn hold(&self, project: &ProjectCode, task: &TaskKey) -> Held {
        let held = (project.to_string(), task.to_string());
        self.lock().insert(held.clone());
        Held {
            all: self.clone(),
            held,
        }
    }

    /// Whether recovery holds `task` of the repository `project`.
    pub(crate) fn holds(&self, project: &ProjectCode, task: &TaskKey) -> bool {
        self.lock()
            .contains(&(project.to_string(), task.to_string()))
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<(String, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The hold of recovery on one Task, which its drop ends.
struct Held {
    all: Recovering,
    held: (String, String),
}

impl Drop for Held {
    fn drop(&mut self) {
        self.all.lock().remove(&self.held);
    }
}

/// Whether the log folder `log` names a Run or a plan: it holds a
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
                        || line.contains("plan.applied")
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
    /// The last commit of each Task the records name.
    commits: BTreeMap<String, LastCommit>,
    /// The stored report of each Run that [`read_reports`] was asked for.
    reports: BTreeMap<String, AgentReport>,
}

/// What the records say of the last commit the hub made for a Task.
#[derive(Debug, Clone, Default)]
struct LastCommit {
    /// The commit its `committed` step or its `commit.done` names.
    made: Option<ObjectId>,
    /// The `commit.intent` after that one, whose commit may be there.
    announced: Option<CommitIntent>,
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

    /// What the records say of the last commit of `task`.
    fn commit(&mut self, task: &TaskKey) -> &mut LastCommit {
        self.commits.entry(task.to_string()).or_default()
    }

    /// Whether the worker of `run` is done: its report is stored or, for a Run
    /// that works `in_batch`, its work is committed.
    fn is_done(&self, run: &RunKey, in_batch: bool) -> bool {
        let last = || {
            let mut steps = self.steps.iter().rev();
            steps.find(|step| step.run.as_ref() == Some(run))
        };
        self.reports.contains_key(run.as_str())
            || in_batch
                && last().is_some_and(|last| {
                    matches!(
                        last.step,
                        BatchStepDone::Committed(_)
                            | BatchStepDone::Gated(_)
                            | BatchStepDone::Landed(_)
                    )
                })
    }

    /// Forgets the commit of the Task `run` worked for, whose branch starts
    /// over from that of its Milestone as the commit did not apply there.
    fn conflicted(&mut self, run: &RunKey) {
        let of_run = |step: &&BatchStep| step.run.as_ref() == Some(run);
        let task = self.steps.iter().rfind(of_run);
        if let Some(task) = task.and_then(|step| step.task.as_ref()) {
            self.commits.remove(task.as_str());
        }
    }

    /// Whether the worker of `run` reported on `task`, but no stored report can
    /// be read, and the hub made no commit of the work yet.
    fn lacks_report(&self, task: &TaskKey, run: &RunKey) -> bool {
        matches!(self.last_step(task, run), Some(BatchStepDone::Reported(_)))
            && !self.reports.contains_key(run.as_str())
    }

    /// The last step of `task`, when it is one of `run`.
    fn last_step(&self, task: &TaskKey, run: &RunKey) -> Option<&BatchStepDone> {
        self.steps
            .iter()
            .rfind(|step| step.task.as_ref() == Some(task))
            .filter(|step| step.run.as_ref() == Some(run))
            .map(|step| &step.step)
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
    mut facts: Facts,
) -> Result<Recovered, RecoveryError> {
    let mut recovered = Recovered::default();
    let (mut interrupted, queued, owed, reviewers) = {
        let alone = state.mutating().await;
        let runs = state.load_runs_locked(&alone).await?;
        remove_ended_homes(hub, state, runs).await;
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
        let wanted = state.read(|index| {
            let left = running.iter().chain(&interrupted);
            let ended = unfinished(index, runs).into_iter();
            left.filter(|run| works_in_batch(index, run, runs))
                .cloned()
                .chain(ended.filter_map(|one| one.last.map(|(run, _)| run)))
                .collect()
        });
        facts.reports = read_reports(state, wanted).await?;
        for run in running {
            // Only its end is missing for one that is done.
            let in_batch = state.read(|index| works_in_batch(index, &run, runs));
            if !facts.is_done(&run, in_batch) {
                mark(state, &run).await?;
                recovered.marked.push(run.clone());
            }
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
                    in_batch: state.read(|index| works_in_batch(index, &run, runs)),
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
        end_review(hub, state, &one).await;
    }
    let (reviews, queued): (Vec<_>, Vec<_>) = queued
        .into_iter()
        .partition(|(row, _)| is_reviewer(&row.key));
    for (row, _) in reviews {
        // The gates of an audit run under its first auditor Run, which is
        // QUEUED until they are done.
        if state.read(|index| index.is_audit_run(row.key.as_str()))
            && reap(&instance, &project, &row.key).await
        {
            remove_left_audit(state, &row.key).await;
        }
        let message = not_resumed(state, &row.key);
        let ended =
            queue::end_unstarted(hub, state, &row.key, REVIEW_NOT_RESUMED, message, None).await;
        if let Err(error) = ended {
            tracing::error!(run = row.key.as_str(), %error, "the queued reviewer Run was not ended");
        }
    }
    let interrupted = leave_doubtful(state, &facts, interrupted, &mut recovered).await;
    let (done, interrupted): (Vec<_>, Vec<_>) = interrupted
        .into_iter()
        .partition(|one| facts.is_done(&one.run, one.in_batch));
    for one in done {
        if let Err(error) = complete(hub, state, &one.run).await {
            tracing::error!(run = one.run.as_str(), %error, "the Run whose worker is done was not ended");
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
        if !recovered.planned.is_empty() {
            let more = format!(", {} Tasks PLANNED again", recovered.planned.len());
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
    // Every Run of a Task that goes on is written by now.
    for work in repair(state, &facts, &mut recovered).await {
        let held = hub.workers.recovering.hold(state.project(), &work.task);
        // Live, so that the hub does not exit as idle under it.
        let channels = hub.workers.register(&work.run, state.project());
        channels.status.send_replace(RunStatus::Completed);
        recovered.finishing.push(work.task.clone());
        let (hub, state) = (Arc::clone(hub), Arc::clone(state));
        tokio::spawn(async move {
            tokio::select! {
                () = state.draining() => {}
                () = work.finish(&hub, &state) => {}
            }
            drop((channels, held));
        });
    }
    admit(hub, state, starts).await;
    for late in late {
        recovered.late.push(late.interrupted.run.clone());
        tokio::spawn(late.finish(Arc::clone(hub), Arc::clone(state), Arc::clone(&facts)));
    }
    if let Some(notice) = standing(state, Cause::NotRecovered, None)
        && let Err(error) = notice::clear(state, notice, "it is recovered".to_owned()).await
    {
        tracing::error!(%error, "the notice of the recovery was not cleared");
    }
    reported?;
    Ok(recovered)
}

/// The Runs of `created` that failed on infrastructure and never got their
/// one retry, with their Tasks, as `facts` and `index` say: the last Run of
/// a Task still in work, itself no retry. A Task with a later Run went on
/// without the retry, and one whose Run of a Batch was lost with the hub is
/// PLANNED again instead.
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
            let is_lost =
                ending.class == RunExitClass::HubRestart && index.run_batch(run.as_str()).is_some();
            ending.class.policy() == ExitPolicy::InfrastructureRetry && !ending.refused && !is_lost
        })
    };
    last.into_values()
        .filter(|(row, task)| {
            row.retry_of.is_none() && failed(&row.key) && is_in_work(index, runs, task)
        })
        .map(|(row, task)| (row.key.clone(), task.clone()))
        .collect()
}

/// Whether `run` does the work of a Task for a Batch.
fn works_in_batch(index: &Index, run: &RunKey, runs: RunsLoaded) -> bool {
    index.run_batch(run.as_str()).is_some() && !review::is_reviewer(index, run, runs)
}

/// Writes that the hub stopped under the RUNNING `run`.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn mark(state: &RepoState, run: &RunKey) -> Result<(), StoreError> {
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Interrupted, None);
    set.cause = Some(RunStatusCause::HubRestart);
    write(state, Body::RunStatus(set)).await
}

/// Ends `run` COMPLETED, whose worker was done before an earlier hub
/// stopped; its Run home goes. A Run that ended stays as it is.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or of a record.
async fn complete(hub: &Hub, state: &RepoState, run: &RunKey) -> Result<(), StoreError> {
    hub.workers.remove_run_home(state.project(), run).await;
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    let status = state.read(|index| run_status(index, run, runs));
    if status.is_none_or(is_terminal) {
        return Ok(());
    }
    if status == Some(RunStatus::Interrupted) {
        // An INTERRUPTED Run completes through RUNNING only.
        let mut set = RunStatusSet::moved(run.clone(), RunStatus::Running, None);
        set.cause = Some(RunStatusCause::Resume);
        set.worktree_disposition = Some(WorktreeDisposition::Keep);
        write(state, Body::RunStatus(set)).await?;
    }
    let set = RunStatusSet::moved(run.clone(), RunStatus::Completed, None);
    write(state, Body::RunStatus(set)).await
}

/// Removes the Run homes of the ended Runs of `state`: a gate that was
/// dropped with its hub left the one it made for a Run that was over. One that
/// cannot be removed is logged.
async fn remove_ended_homes(hub: &Hub, state: &RepoState, runs: RunsLoaded) {
    // Without the folder there is no home to remove.
    let Ok(mut homes) = tokio::fs::read_dir(&hub.workers.runs).await else {
        return;
    };
    let project = state.project();
    let prefix = format!("{project}-");
    while let Ok(Some(home)) = homes.next_entry().await {
        let name = home.file_name();
        let run = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix)?.parse::<RunKey>().ok());
        let Some(run) = run else {
            continue;
        };
        let has_ended = state
            .read(|index| run_status(index, &run, runs))
            .is_some_and(is_terminal);
        if has_ended && !hub.workers.is_live(project, &run) {
            hub.workers.remove_run_home(project, &run).await;
        }
    }
}

/// Ends the interrupted reviewer or auditor Run `one`. The worktree of its
/// audit goes too, unless a process of it may still be there. A failure is
/// logged.
async fn end_review(hub: &Hub, state: &RepoState, one: &Interrupted) {
    if one.gone {
        remove_left_audit(state, &one.run).await;
    }
    let message = not_resumed(state, &one.run);
    if let Err(error) = end_kept(hub, state, &one.run, REVIEW_NOT_RESUMED, message).await {
        tracing::error!(run = one.run.as_str(), %error, "the interrupted reviewer Run was not ended");
    }
}

/// Removes the worktree of the audit the auditor Run `run` of `state` was
/// made for, when it is there and the hub's own: a gate that was stopped with
/// its hub may have changed it, and the next audit refuses a changed one. A
/// worktree that stays is logged, and the next audit says why it does not
/// start.
async fn remove_left_audit(state: &RepoState, run: &RunKey) {
    let found = state.read(|index| {
        if !index.is_audit_run(run.as_str()) {
            return None;
        }
        let EntityRow::Run(row) = index.row(EntityKind::Run, run.as_str())? else {
            return None;
        };
        let RunBinding::Task(task) = &row.binding else {
            return None;
        };
        let EntityRow::Task(task) = index.row(EntityKind::Task, task.as_str())? else {
            return None;
        };
        let batch = task.batch.clone()?;
        let milestone = index.batch_milestone(batch.as_str())?;
        let EntityRow::Milestone(row) = index.row(EntityKind::Milestone, milestone.as_str())?
        else {
            return None;
        };
        Some((batch, row.branch.clone()?))
    });
    let Some((batch, branch)) = found else {
        return;
    };
    let name = format!("audit-{}", batch.as_str().to_lowercase());
    let (main, path) = (state.repo().main_root.clone(), state.repo().worktree(&name));
    let removed = tokio::task::spawn_blocking(move || {
        eawf_git::worktree::remove_left_audit(&main, &path, &branch)
            .map_err(|error| error.to_string())
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    if let Err(error) = removed {
        tracing::error!(
            batch = batch.as_str(),
            error,
            "the worktree of an audit was left"
        );
    }
}

/// Leaves each Run of `interrupted` that works for a Batch and may still have
/// a process as it is, with every other Run of its Task there: a worker that
/// resumed or started beside that process would write the same worktree. One
/// whose report `facts` lack is left too, as its worker would do its turn
/// again. A notice says how the operator has the Task go on; a later start
/// that finds no process clears it.
///
/// Returns the others.
async fn leave_doubtful(
    state: &RepoState,
    facts: &Facts,
    interrupted: Vec<Interrupted>,
    recovered: &mut Recovered,
) -> Vec<Interrupted> {
    let doubtful: BTreeSet<String> = interrupted
        .iter()
        .filter(|one| one.in_batch && !one.gone)
        .filter_map(|one| match &one.binding {
            RunBinding::Task(task) => Some(task.to_string()),
            RunBinding::Job(_) | RunBinding::Helper => None,
        })
        .collect();
    let mut kept = Vec::new();
    for one in interrupted {
        let task = match &one.binding {
            RunBinding::Task(task)
                if doubtful.contains(task.as_str())
                    || one.in_batch && facts.lacks_report(task, &one.run) =>
            {
                task.clone()
            }
            RunBinding::Task(_) | RunBinding::Job(_) | RunBinding::Helper => {
                if one.in_batch {
                    clear_doubt(state, &one.run, "no process of it is left").await;
                }
                kept.push(one);
                continue;
            }
        };
        let run = &one.run;
        // A Run whose report is stored is not marked yet.
        if is_running(state, run)
            && let Err(error) = mark(state, run).await
        {
            tracing::error!(run = run.as_str(), %error, "the Run was not marked as interrupted");
        }
        let tree = state.repo().worktree(&task.as_str().to_lowercase());
        let tree = tree.display();
        let text = if doubtful.contains(task.as_str()) {
            format!(
                "{run} of {task} waits: the hub restarted and could not make sure that no process of it is left. Look for a program that still works in {tree}, end it, then run eawf run cancel {run} and eawf run dispatch {task}"
            )
        } else {
            format!(
                "{run} of {task} waits: its worker reported, but the hub cannot read the report, so it commits nothing. The work is in {tree}. To have another worker go on from it, run eawf run cancel {run} and eawf run dispatch {task}"
            )
        };
        let subject = queue::run_urn(state.project(), run).ok();
        file_once(state, Cause::RunInDoubt, subject, text).await;
        recovered.in_doubt.push(one.run);
    }
    kept
}

/// Whether `run` is RUNNING, as the loaded `run` stream of `state` says.
fn is_running(state: &RepoState, run: &RunKey) -> bool {
    state.read(|index| {
        index
            .runs_loaded()
            .and_then(|runs| run_status(index, run, runs))
            == Some(RunStatus::Running)
    })
}

/// The notice of `cause` about `subject` that stands in `state`.
fn standing(state: &RepoState, cause: Cause, subject: Option<&Urn>) -> Option<Notice> {
    let key = notice::key(cause, subject);
    state.read(|index| index.notices(index.runs_loaded()?).get(&key).cloned())
}

/// Files the notice of `cause` about `subject` with `text`, unless it stands
/// with that text. One that is not filed is logged, as is a `subject` that did
/// not form.
async fn file_once(state: &RepoState, cause: Cause, subject: Option<Urn>, text: String) {
    let Some(subject) = subject else {
        tracing::error!(%cause, text, "the notice has no subject");
        return;
    };
    if standing(state, cause, Some(&subject)).is_some_and(|notice| notice.text == text) {
        return;
    }
    if let Err(error) = notice::file(state, cause, Some(subject), text).await {
        tracing::error!(%cause, %error, "the notice was not filed");
    }
}

/// Clears the notice of `cause` about `subject` with `text`, if one stands. One
/// that stays is logged.
async fn clear_notice(state: &RepoState, cause: Cause, subject: Option<Urn>, text: &str) {
    if let Some(notice) = subject.and_then(|subject| standing(state, cause, Some(&subject)))
        && let Err(error) = notice::clear(state, notice, text.to_owned()).await
    {
        tracing::error!(%cause, %error, "the notice was not cleared");
    }
}

/// Clears the notice that a process of `run` may be left, if one stands, with
/// `text` for why it is over. One that stays is logged.
pub(crate) async fn clear_doubt(state: &RepoState, run: &RunKey, text: &str) {
    let subject = queue::run_urn(state.project(), run).ok();
    clear_notice(state, Cause::RunInDoubt, subject, text).await;
}

/// Clears that notice of every Run of `task`, as the new Run `run` works for
/// it. One can stand after its Run was cancelled, when the hub stopped first.
pub(crate) async fn clear_doubts(state: &RepoState, task: &TaskKey, run: &RunKey) {
    let earlier = state.read(|index| Some(runs_of(index, index.runs_loaded()?, task)));
    let text = format!("{run} was created for {task}");
    for (earlier, _) in earlier.unwrap_or_default() {
        clear_doubt(state, &earlier, &text).await;
    }
}

/// A Task of a Batch at work that has a claim or a worker by its status.
struct Unfinished {
    batch: BatchKey,
    task: TaskKey,
    /// The last Run that does its work, with its status.
    last: Option<(RunKey, RunStatus)>,
}

/// The CLAIMED and RUNNING Tasks of the Batches that are not over, of each
/// ACTIVE Milestone of `index`.
fn unfinished(index: &Index, runs: RunsLoaded) -> Vec<Unfinished> {
    let is_over = |batch: &BatchKey| {
        let status = index.moved_status(EntityKind::Batch, batch.as_str());
        status == Some(BatchStatus::Completed.as_str())
            || status == Some(BatchStatus::Cancelled.as_str())
    };
    index
        .created_rows()
        .filter_map(|row| match row {
            EntityRow::Milestone(row) => Some(row.key.as_str()),
            EntityRow::Track(_) | EntityRow::Batch(_) | EntityRow::Task(_) | EntityRow::Run(_) => {
                None
            }
        })
        .filter(|key| {
            index.moved_status(EntityKind::Milestone, key) == Some(MilestoneStatus::Active.as_str())
        })
        .flat_map(|key| index.milestone_batches(key))
        .filter(|batch| !is_over(batch))
        .flat_map(|batch| {
            let tasks = index.batch_tasks(batch.as_str()).iter();
            tasks.map(move |task| (batch, task))
        })
        .filter(|(_, task)| {
            matches!(
                task_status::task_status(index, task, runs),
                Some(TaskStatus::Claimed | TaskStatus::Running)
            )
        })
        .map(|(batch, task)| Unfinished {
            batch: batch.clone(),
            task: task.clone(),
            last: runs_of(index, runs, task).pop(),
        })
        .collect()
}

/// What a Task that no Run works for is missing.
#[derive(Debug)]
enum Missing {
    /// A Run: its claim led to none.
    Run,
    /// The move that its last Run means for it.
    Move(RunMove),
    /// The report of its completed Run, which cannot be read.
    Report,
    /// The commit of the stored report, then its gates.
    Commit(Box<AgentReport>),
    /// The gates on this commit.
    Gates(ObjectId),
}

/// Returns what the Task of `one` is missing, as `facts` say; `None` while a
/// Run goes on for it or is owed to it. `is_retry` says whether its last Run
/// was a retry.
fn missing(facts: &Facts, one: &Unfinished, is_retry: bool) -> Option<Missing> {
    let Some((run, status)) = &one.last else {
        return Some(Missing::Run);
    };
    let moved = match status {
        RunStatus::Queued | RunStatus::Running | RunStatus::Suspended | RunStatus::Interrupted => {
            return None;
        }
        RunStatus::Cancelled => RunMove::Cancelled,
        RunStatus::Failed => match facts.endings.get(run.as_str()) {
            Some(ending)
                if !is_retry
                    && !ending.refused
                    && ending.class.policy() == ExitPolicy::InfrastructureRetry =>
            {
                if ending.class != RunExitClass::HubRestart {
                    return None;
                }
                RunMove::Lost
            }
            Some(_) | None => RunMove::Failed,
        },
        RunStatus::Completed => {
            match (
                facts.last_step(&one.task, run),
                facts.reports.get(run.as_str()),
            ) {
                (Some(BatchStepDone::Gated(gated)), _) if !gated.passed => RunMove::Failed,
                // A landed Task goes the last step with its Batch.
                (Some(BatchStepDone::Gated(_) | BatchStepDone::Landed(_)), _) => RunMove::Proved,
                (Some(BatchStepDone::Committed(committed)), _) => {
                    return Some(Missing::Gates(committed.sha.clone()));
                }
                (_, Some(report)) => return Some(Missing::Commit(Box::new(report.clone()))),
                (_, None) if facts.lacks_report(&one.task, run) => return Some(Missing::Report),
                (_, None) => RunMove::Lost,
            }
        }
    };
    Some(Missing::Move(moved))
}

/// Writes what each Task of a Batch at work is missing once its Run is over:
/// its move, or the steps before a commit. One Task that fails is logged and
/// the next one is repaired all the same.
///
/// Returns the work that is left, which runs programs of the repository.
async fn repair(state: &RepoState, facts: &Facts, recovered: &mut Recovered) -> Vec<Finish> {
    let mut left = Vec::new();
    let Some(all) = state.read(|index| Some(unfinished(index, index.runs_loaded()?))) else {
        return left;
    };
    for one in all {
        let is_retry = one.last.as_ref().is_some_and(|(run, _)| {
            state.read(|index| {
                matches!(
                    index.row(EntityKind::Run, run.as_str()),
                    Some(EntityRow::Run(row)) if row.retry_of.is_some()
                )
            })
        });
        let Some(missing) = missing(facts, &one, is_retry) else {
            continue;
        };
        tracing::info!(task = one.task.as_str(), ?missing, "a Task is repaired");
        match repaired(state, facts, &one, missing).await {
            Ok(Some(work)) => left.push(work),
            Ok(None) => {
                let status = state
                    .read(|index| task_status::task_status(index, &one.task, index.runs_loaded()?));
                if status == Some(TaskStatus::Planned) {
                    recovered.planned.push(one.task);
                }
            }
            Err(error) => {
                tracing::error!(task = one.task.as_str(), %error, "the Task was not repaired");
            }
        }
    }
    left
}

/// Writes the records `missing` names for the Task of `one`.
///
/// Returns what is left to run for it.
///
/// # Errors
///
/// Returns the store's refusal of a record.
async fn repaired(
    state: &RepoState,
    facts: &Facts,
    one: &Unfinished,
    missing: Missing,
) -> Result<Option<Finish>, StoreError> {
    let Some((run, status)) = &one.last else {
        let alone = state.mutating().await;
        task_status::give_back(state, &alone, &one.task).await?;
        return Ok(None);
    };
    let moved = match &missing {
        Missing::Move(moved) => {
            // First, as no later start looks at a Task that moved on.
            if matches!(moved, RunMove::Proved) {
                let subject = queue::task_urn(state.project(), &one.task).ok();
                clear_notice(state, Cause::GatesNotRun, subject, "its work is finished").await;
            }
            Some(*moved)
        }
        Missing::Commit(report) => {
            reported_steps(state, facts, one, run, report).await?;
            (!delivers(report)).then_some(RunMove::Failed)
        }
        Missing::Report => {
            let (task, subject) = (&one.task, queue::run_urn(state.project(), run).ok());
            let tree = state.repo().worktree(&task.as_str().to_lowercase());
            let text = format!(
                "the hub cannot read the report of {run}, which is COMPLETED, so it commits nothing. The work is in {}",
                tree.display()
            );
            write(
                state,
                Body::RunError(RunError {
                    run: run.clone(),
                    code: REPORT_UNREADABLE.to_owned(),
                    class: ErrorSide::Hub,
                    message: text,
                    diagnostic_ref: None,
                }),
            )
            .await?;
            // An earlier hub may have filed it, and the fix loop asks now.
            clear_notice(state, Cause::RunInDoubt, subject, "its Task is FAILED").await;
            Some(RunMove::Failed)
        }
        Missing::Run | Missing::Gates(_) => None,
    };
    // A worker that ended its work was at it, whether or not its Task says so.
    let started = (*status == RunStatus::Completed && moved != Some(RunMove::Lost))
        .then_some(RunMove::Started);
    {
        let alone = state.mutating().await;
        for moved in started.into_iter().chain(moved) {
            task_status::follow(state, &alone, run, moved).await?;
        }
    }
    let rest = match missing {
        Missing::Commit(report) if delivers(&report) => Rest::Commit(report),
        Missing::Gates(commit) => Rest::Gates(commit),
        Missing::Commit(_) | Missing::Report | Missing::Run | Missing::Move(_) => {
            return Ok(None);
        }
    };
    Ok(Some(Finish {
        batch: one.batch.clone(),
        task: one.task.clone(),
        run: run.clone(),
        rest,
    }))
}

/// Journals the `dispatched` and the `reported` step of the Run `run` of `one`
/// that are missing beside its stored `report`.
///
/// # Errors
///
/// Returns the refusal of [`journal::append`].
async fn reported_steps(
    state: &RepoState,
    facts: &Facts,
    one: &Unfinished,
    run: &RunKey,
    report: &AgentReport,
) -> Result<(), StoreError> {
    let last = facts.last_step(&one.task, run);
    let mut steps = Vec::new();
    if last.is_none() {
        let session = facts
            .session(run)
            .or_else(|| facts.opened.get(run.as_str()))
            .cloned();
        // Nobody can tell now what an earlier Run had left.
        let is_first = state.read(|index| {
            let mut all = runs_of(index, index.runs_loaded()?, &one.task).into_iter();
            Some(!all.any(|(earlier, _)| earlier < *run))
        });
        steps.push(BatchStepDone::Dispatched(DispatchedRef {
            provider_session: session.unwrap_or_default(),
            head: None,
            had_changes: is_first != Some(true),
        }));
    }
    if !matches!(last, Some(BatchStepDone::Reported(_))) {
        steps.push(BatchStepDone::Reported(ReportedRef {
            verdict: stored_verdict(report.verdict),
        }));
    }
    for step in steps {
        let (task, run) = (Some(one.task.clone()), Some(run.clone()));
        journal::append(state, one.batch.clone(), task, run, step).await?;
    }
    Ok(())
}

/// The work of a Task whose worker is done, which an earlier hub left.
#[derive(Debug)]
struct Finish {
    batch: BatchKey,
    task: TaskKey,
    /// The Run whose work it is.
    run: RunKey,
    rest: Rest,
}

/// What is left to run.
#[derive(Debug)]
enum Rest {
    /// The commit of what this report lists, then the gates.
    Commit(Box<AgentReport>),
    /// The gates on this commit.
    Gates(ObjectId),
}

/// How the rest of the work ended.
enum Finished {
    /// Each gate passed.
    Proved,
    /// A gate did not pass, or the work was refused, which the Run's error
    /// says.
    Failed,
    /// The gates gave no result or could not start, which a notice about the
    /// Task says.
    NotRun,
}

impl Finish {
    /// Commits the work where that is left, runs the gates on the commit and
    /// moves the Task as they say, once no gate an earlier hub started for the
    /// Run is left. No worker starts. What may pass, such as
    /// other gates in the worktree or a provider with no login, is tried again
    /// until it does, with one notice that says what it waits for.
    async fn finish(&self, hub: &Arc<Hub>, state: &Arc<RepoState>) {
        let subject = || queue::task_urn(state.project(), &self.task).ok();
        // No gate runs off Linux, so none can be left there.
        let mut is_gone = !cfg!(target_os = "linux");
        let finished = loop {
            // Once only, as later a gate of this hub can run for the Run.
            if !is_gone {
                is_gone = reap(&hub.workers.instance, state.project(), &self.run).await;
            }
            let tried = if is_gone {
                self.once(hub, state).await
            } else {
                Err(format!("a process of {} may be left", self.run))
            };
            let why = match tried {
                Ok(finished) => break finished,
                Err(why) => why,
            };
            let text = format!(
                "{} waits: the hub restarted after {} did its work and cannot finish it yet: {why}; it tries again by itself",
                self.task, self.run
            );
            file_once(state, Cause::GatesNotRun, subject(), text).await;
            tokio::time::sleep(AGAIN).await;
        };
        let moved = if matches!(finished, Finished::Proved) {
            RunMove::Proved
        } else {
            RunMove::Failed
        };
        if !matches!(finished, Finished::NotRun) {
            clear_notice(state, Cause::GatesNotRun, subject(), "its work is finished").await;
        }
        let alone = state.mutating().await;
        if let Err(error) = task_status::follow(state, &alone, &self.run, moved).await {
            tracing::error!(task = self.task.as_str(), %error, "the Task was not moved");
        }
    }

    /// [`Finish::finish`], tried once.
    ///
    /// # Errors
    ///
    /// Returns what it waits for when another try may end in another way.
    async fn once(&self, hub: &Arc<Hub>, state: &Arc<RepoState>) -> Result<Finished, String> {
        let (task, run) = (&self.task, &self.run);
        let start = crate::ops::dispatch::start_for(hub, state, task, run.clone(), true)
            .await
            .map_err(reason)?;
        let tree = {
            let (main, key) = (state.repo().main_root.clone(), task.clone());
            let path = state.repo().worktree(&task.as_str().to_lowercase());
            tokio::task::spawn_blocking(move || eawf_git::worktree::ensure(&main, &path, &key))
                .await
                .map_err(|error| error.to_string())?
        };
        let tree = match tree {
            Ok(tree) => tree,
            Err(
                error @ (WorktreeError::Held { .. }
                | WorktreeError::Resetting { .. }
                | WorktreeError::Git(_)),
            ) => return Err(error.to_string()),
            Err(error) => {
                let why = format!(
                    "{WORKTREE_REDIRECTED}: the work of {run} for {task} is not finished, as its worktree cannot be trusted: {error}. No command of this version moves the Task on"
                );
                self.refused(state, WORKTREE_REDIRECTED, &why).await?;
                let subject = queue::task_urn(state.project(), task).ok();
                file_once(state, Cause::GatesNotRun, subject, why).await;
                return Ok(Finished::NotRun);
            }
        };
        let commit = match &self.rest {
            Rest::Gates(commit) => commit.clone(),
            Rest::Commit(report) => {
                let work = (&tree, &**report);
                match commit_ended(&hub.workers, state, &start, &self.batch, work).await {
                    Ok(commit) => commit,
                    Err(
                        error @ (CommitError::NotBegun(_)
                        | CommitError::Store(_)
                        | CommitError::Joined(_)),
                    ) => return Err(error.to_string()),
                    Err(error @ CommitError::Jail(_)) if JAIL_MAY_COME => {
                        return Err(error.to_string());
                    }
                    Err(error) => {
                        for body in hook_output(&hub.workers, run, &error) {
                            write(state, body)
                                .await
                                .map_err(|error| error.to_string())?;
                        }
                        return self.refused(state, error.code(), &error).await;
                    }
                }
            }
        };
        let proof = Proof {
            task: task.clone(),
            run: run.clone(),
            commit,
            tree,
            settings: gate_settings(&start),
            limit: GATE_LIMIT,
        };
        let never = std::future::pending();
        match gates::prove(&hub.workers, state, self.batch.clone(), &proof, never).await {
            Ok(gated) if gated.passed => Ok(Finished::Proved),
            Ok(_) => Ok(Finished::Failed),
            Err(
                error @ (GateError::Busy(_)
                | GateError::Unrecorded(_)
                | GateError::Store(_)
                | GateError::Joined(_)),
            ) => Err(error.to_string()),
            Err(error @ GateError::Jail(_)) if JAIL_MAY_COME => Err(error.to_string()),
            Err(error) => {
                let text = gates::file_not_run(state, &proof, &error).await;
                let code = if matches!(error, GateError::HeadMoved { .. }) {
                    HEAD_MOVED
                } else {
                    Cause::GatesNotRun.as_str()
                };
                self.refused(state, code, &text).await?;
                Ok(Finished::NotRun)
            }
        }
    }

    /// Records on the Run that its work is refused, with `code` and `why`.
    ///
    /// # Errors
    ///
    /// Returns the store's refusal of the record.
    async fn refused(
        &self,
        state: &RepoState,
        code: &str,
        why: &impl ToString,
    ) -> Result<Finished, String> {
        let error = RunError {
            run: self.run.clone(),
            code: code.to_owned(),
            class: ErrorSide::Hub,
            message: why.to_string(),
            diagnostic_ref: None,
        };
        write(state, Body::RunError(error))
            .await
            .map_err(|error| error.to_string())?;
        Ok(Finished::Failed)
    }
}

/// Whether a jail that does not start may do so later: no gate runs off Linux.
const JAIL_MAY_COME: bool = cfg!(target_os = "linux");

/// The `run.error` code of a commit that is not the head of its Task branch.
const HEAD_MOVED: &str = "head_moved";

/// Returns what the packet of the Run `start` of a Batch says of the work of
/// the Run before it, when that one was lost with a hub; `None` otherwise. The
/// worker gets the copy [`offer_patch`] makes of what [`last_saved`] finds.
/// Without a copy a notice about that Run names its patches for the operator. A
/// failure is logged.
pub(crate) async fn lost_work(state: &RepoState, start: &Start) -> Option<Lost> {
    start.batch.as_ref()?;
    let folder = state.repo().runtime_path(RuntimeKind::Recovery);
    let earlier = state.read(|index| {
        let runs = index.runs_loaded()?;
        let mut earlier = runs_of(index, runs, &start.task);
        earlier.retain(|(run, _)| run.as_str() < start.run.as_str());
        let launched = |run: &RunKey| index.launched_on(run.as_str(), runs).is_some();
        Some(
            earlier
                .into_iter()
                .map(|(run, _)| (launched(&run), run))
                .collect::<Vec<_>>(),
        )
    });
    let (main, task) = (state.repo().main_root.clone(), start.task.clone());
    let path = state.repo().worktree(&task.as_str().to_lowercase());
    let found = tokio::task::spawn_blocking(move || {
        let (run, patches) = last_saved(&folder, &earlier.unwrap_or_default()).unzip();
        let patches = patches.unwrap_or_default();
        let lost = offer_patch(&main, &path, &task, &patches).unwrap_or_else(|error| {
            tracing::error!(
                task = task.as_str(),
                error,
                "the copy of the saved patch was not made or not removed"
            );
            (!patches.is_empty()).then_some(Lost::Unavailable)
        });
        (run, patches, lost)
    })
    .await;
    let (run, patches, lost) = match found {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(task = start.task.as_str(), %error, "the saved patch was not looked for");
            return None;
        }
    };
    let why = match &lost {
        Some(Lost::TooLarge) => "it is too large",
        Some(Lost::Unreadable) => "it is empty or cut off",
        Some(Lost::Unavailable) => "no copy of it could be made",
        Some(Lost::Saved(_)) | None => return lost,
    };
    if let Some(run) = run {
        let text = format!(
            "the next worker of {} is not given what was saved of the work of {run}, as {why}; it is in {}",
            start.task,
            files(&patches)
        );
        let subject = queue::run_urn(state.project(), &run).ok();
        file_once(state, Cause::HubRestarted, subject, text).await;
    }
    lost
}

/// Returns the last of the Runs `earlier` whose patches in `folder` hold a
/// change, with these patches: a Run lost before it did anything leaves one
/// without, which is whole all the same.
/// A launched Run, which the flag says, that left no patch was not lost with a
/// hub, so those before it are not looked at: their work may be done over by
/// now.
fn last_saved(folder: &Path, earlier: &[(bool, RunKey)]) -> Option<(RunKey, Vec<PathBuf>)> {
    for (launched, run) in earlier.iter().rev() {
        let patches = patches_of(&folder.join(format!("{run}.patch")));
        if patches.iter().any(|patch| holds_a_change(patch)) {
            return Some((run.clone(), patches));
        }
        if *launched && patches.is_empty() {
            break;
        }
    }
    None
}

/// Whether a patch was saved of the worktree in which `run` of `state` worked.
pub(crate) fn has_patch(state: &RepoState, run: &RunKey) -> bool {
    let folder = state.repo().runtime_path(RuntimeKind::Recovery);
    folder.join(format!("{run}.patch")).exists()
}

/// A patch that was saved of a worktree.
pub(crate) struct SavedPatch {
    /// Where it is.
    pub(crate) file: PathBuf,
    /// Whether it goes on to its end, so that it can be read.
    pub(crate) is_whole: bool,
}

/// Returns the patches saved of the Runs of `task` in `state`, in order, that
/// hold a change on a path the Task may write, or may, as they are not whole.
pub(crate) async fn saved_work(
    state: &RepoState,
    runs: RunsLoaded,
    task: &TaskKey,
) -> Vec<SavedPatch> {
    let folder = state.repo().runtime_path(RuntimeKind::Recovery);
    let (all, claims) = state.read(|index| {
        let claims = index.write_claims(task.as_str()).to_vec();
        (runs_of(index, runs, task), claims)
    });
    let found = tokio::task::spawn_blocking(move || {
        let is_work = |path: Option<&str>| path.is_none_or(|path| fix::is_claimed(&claims, path));
        all.iter()
            .flat_map(|(run, _)| patches_of(&folder.join(format!("{run}.patch"))))
            .filter(|patch| changes(patch, is_work))
            .map(|file| SavedPatch {
                is_whole: is_whole(&file).unwrap_or(false),
                file,
            })
            .collect()
    });
    found.await.unwrap_or_else(|error| {
        tracing::error!(task = task.as_str(), %error, "the saved patches were not looked for");
        Vec::new()
    })
}

/// Whether the saved `patch` holds a change below its heading. One that is not
/// whole may.
fn holds_a_change(patch: &Path) -> bool {
    changes(patch, |_| true)
}

/// Whether the saved `patch` holds a change on a path that `is_one`, which gets
/// `None` for a path that git quoted. A patch that is not whole may.
fn changes(patch: &Path, is_one: impl Fn(Option<&str>) -> bool) -> bool {
    if !is_whole(patch).unwrap_or(false) {
        return true;
    }
    fs::File::open(patch).map_or(true, |file| {
        std::io::BufReader::new(file).split(b'\n').any(|line| {
            line.map_or(true, |line| {
                line.strip_prefix(b"diff --git ")
                    .is_some_and(|names| is_one(named(names)))
            })
        })
    })
}

/// Whether the saved `patch` goes on to its end: it has the line [`END`] when
/// its heading says so. One of a version before that line is taken for whole
/// once its heading is over. An empty file is not.
///
/// # Errors
///
/// Returns the system's error when it cannot be read.
fn is_whole(patch: &Path) -> std::io::Result<bool> {
    let mut file = std::io::BufReader::new(fs::File::open(patch)?);
    let (mut line, mut has_end, mut is_over) = (Vec::new(), false, false);
    while !is_over && file.read_until(b'\n', &mut line)? > 0 {
        has_end |= line == ENDS.as_bytes();
        is_over = line == NO_FILTERS.as_bytes() || line.starts_with(b"diff --git ");
        line.clear();
    }
    if !(has_end && is_over) {
        return Ok(is_over);
    }
    let length = file.seek(SeekFrom::End(0))?;
    let at = length.saturating_sub(u64::try_from(END.len()).unwrap_or(u64::MAX));
    file.seek(SeekFrom::Start(at))?;
    file.read_to_end(&mut line)?;
    Ok(line == END.as_bytes())
}

/// The path in `names`, which has it as `a/<path> b/<path>`; `None` for
/// another form.
fn named(names: &[u8]) -> Option<&str> {
    let names = std::str::from_utf8(names).ok()?;
    let (old, new) = names.split_at_checked(names.len() / 2)?;
    let path = old.strip_prefix("a/")?;
    (new.strip_prefix(" b/")? == path).then_some(path)
}

/// The file in the git folder of a Task worktree that a worker finds the
/// patch of an interrupted Run in. No git has a file of that name.
const SAVED_PATCH: &str = "eawf-saved.patch";

/// Puts `patches`, one after the other, at [`SAVED_PATCH`] in the git folder
/// of the worktree at `path` of `task`, in place of an earlier copy; with no
/// patch that one is only removed. The jail hides the folder the patches are
/// saved in and shows this one, where a copy counts as no file of the work. It
/// goes with the worktree, and the hub never reads it, as the worker may
/// change it.
///
/// Returns what the packet is to say; `None` without a patch.
///
/// # Errors
///
/// Returns what stopped it: no sound worktree, a folder at the name, which is
/// left there, or a file that cannot be read, removed or made.
pub(crate) fn offer_patch(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    patches: &[PathBuf],
) -> Result<Option<Lost>, String> {
    // An earlier worker could write in that folder, but not change the folder
    // itself. Its link or FIFO at the name goes before git refuses it.
    let entries = main.join(".git").join("worktrees");
    unlink(
        &entries
            .join(path.file_name().unwrap_or_default())
            .join(SAVED_PATCH),
    )?;
    if patches.is_empty() {
        return Ok(None);
    }
    if !patches.iter().all(|patch| is_whole(patch).unwrap_or(false)) {
        return Ok(Some(Lost::Unreadable));
    }
    if !path.exists() {
        return Err(format!("{} is not there", path.display()));
    }
    let failed = |error: std::io::Error| error.to_string();
    let mut text = Vec::new();
    for patch in patches {
        // One byte more says that there is more.
        let room = (PATCH_MAX + 1).saturating_sub(text.len());
        let room = u64::try_from(room).unwrap_or(u64::MAX);
        let saved = fs::File::open(patch).map_err(failed)?;
        saved.take(room).read_to_end(&mut text).map_err(failed)?;
    }
    if text.len() > PATCH_MAX {
        return Ok(Some(Lost::TooLarge));
    }
    let tree = eawf_git::worktree::ensure(main, path, task).map_err(|error| error.to_string())?;
    let copy = tree.git_dir.join(SAVED_PATCH);
    unlink(&copy)?;
    // It opens nothing that stands at the name, a link included.
    let mut made = fs::File::create_new(&copy).map_err(failed)?;
    if let Err(error) = made.write_all(&text) {
        unlink(&copy)?;
        return Err(error.to_string());
    }
    Ok(Some(Lost::Saved(copy)))
}

/// Removes what stands at `file`, a link and not what it names. Nothing there
/// is no error.
///
/// # Errors
///
/// Returns why it stays, as a folder does.
fn unlink(file: &Path) -> Result<(), String> {
    match fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{} stays: {error}", file.display()))
        }
        Ok(()) | Err(_) => Ok(()),
    }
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

/// The message of a [`REVIEW_NOT_RESUMED`] error for the reviewer or auditor
/// Run `run` of `state`.
fn not_resumed(state: &RepoState, run: &RunKey) -> String {
    let next = if state.read(|index| index.is_audit_run(run.as_str())) {
        "the next audit of its Batch starts another Run"
    } else {
        "the Run it reviewed for asks again"
    };
    format!("{REVIEW_NOT_RESUMED}: the hub that waited for the verdict of {run} is gone; {next}")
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
    is_gone(run, stopped, Path::new(CGROUPS), &[&pattern, &unnamed])
}

/// Where the kernel lists the control groups, a scope's among them.
#[cfg(target_os = "linux")]
const CGROUPS: &str = "/sys/fs/cgroup";

/// Whether every process of `run` is gone, as the `systemctl stop` of its
/// scopes `patterns` that gave `stopped` says. One that failed may have found
/// no user manager, or a scope that had just ended by itself, so then the Run
/// is gone when no scope of it is below `cgroups`. A failure that leaves it in
/// doubt is logged.
#[cfg(target_os = "linux")]
fn is_gone(
    run: &RunKey,
    stopped: std::io::Result<std::process::Output>,
    cgroups: &Path,
    patterns: &[&str],
) -> bool {
    match stopped {
        Ok(output) if output.status.success() => return true,
        Ok(_) if has_scope(cgroups, patterns).is_ok_and(|has| !has) => return true,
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

/// Whether a control group below `root` is a scope one of `patterns` names:
/// what stands before its first wildcard, then digits alone.
///
/// # Errors
///
/// Returns why a folder could not be listed; one that went meanwhile has no
/// scope.
#[cfg(target_os = "linux")]
fn has_scope(root: &Path, patterns: &[&str]) -> std::io::Result<bool> {
    let is_named = |name: &str| {
        patterns.iter().any(|pattern| {
            let start = pattern.split(['*', '[']).next().unwrap_or_default();
            name.strip_prefix(start)
                .and_then(|rest| rest.strip_suffix(".scope"))
                .is_some_and(|launch| launch.bytes().all(|byte| byte.is_ascii_digit()))
        })
    };
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && folder != root => {
                continue;
            }
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if entry.file_name().to_str().is_some_and(is_named) {
                return Ok(true);
            }
            folders.push(entry.path());
        }
    }
    Ok(false)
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
    /// Whether the Run was created for a Batch.
    in_batch: bool,
}

impl Interrupted {
    /// What the end of the Run means for its Task, when `keeps` says whether
    /// its worktree waits for the operator; `None` when a retry follows.
    const fn task_move(&self, keeps: bool) -> Option<RunMove> {
        if self.retry_of.is_some() || keeps {
            Some(RunMove::Failed)
        } else if self.in_batch {
            Some(RunMove::Lost)
        } else {
            None
        }
    }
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
    let LastCommit { made, announced } = facts
        .commits
        .get(task.as_str())
        .cloned()
        .unwrap_or_default();
    let (task, run, gone) = (task.clone(), run.clone(), interrupted.gone);
    Begun::Saves(tokio::task::spawn_blocking(move || {
        let folder = folder.map_err(|error| Unsaved::failed(&error))?;
        save_and_reset(&Save {
            main: &main,
            path: &tree,
            task: &task,
            target: made.as_ref(),
            announced: announced.as_ref(),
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
/// once more, or PLANNED again when the Run was created for a Batch, unless
/// the Run was that retry itself, which leaves a notice instead. One whose
/// worktree was not saved ends with an error that says why, and with no retry
/// when [`Unsaved::keeps_the_worktree`].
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
        // The loop of its Batch dispatches the Task anew.
        RunBinding::Task(task) if interrupted.in_batch => {
            if interrupted.retry_of.is_none() && in_work(state, task).await.unwrap_or(false) {
                recovered.planned.push(task.clone());
            }
            None
        }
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
        clear_doubts(state, task, run).await;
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
            format!("{task} is FAILED, and the fix loop starts another Run of it or asks you")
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
/// was the retry, and is PLANNED again with any other Run of a Batch.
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
    if let Some(moved) = interrupted.task_move(false) {
        task_status::follow(state, &alone, run, moved).await?;
    }
    Ok(true)
}

/// Ends the interrupted Run `run`, whose worktree was not saved and reset
/// for the reason `unsaved`: a `run.error` that names it, then FAILED with
/// exit class `hub_restart`, its Run home removed. One that
/// [`Unsaved::keeps_the_worktree`] gets the disposition `keep`, which owes
/// the Task no retry; any other gets none, so the Task keeps its retry. The
/// Task fails with the former and with a Run that was the retry, and is
/// PLANNED again with any other Run of a Batch.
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
    if let Some(moved) = interrupted.task_move(unsaved.keeps_the_worktree()) {
        task_status::follow(state, &alone, run, moved).await?;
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
                    if error.code == LAND_CONFLICT {
                        facts.conflicted(&error.run);
                    }
                }
                Body::BatchStep(step) => {
                    if let (Some(task), BatchStepDone::Committed(committed)) =
                        (&step.task, &step.step)
                    {
                        *facts.commit(task) = LastCommit {
                            made: Some(committed.sha.clone()),
                            announced: None,
                        };
                    }
                    facts.steps.push(step);
                }
                Body::CommitIntent(intent) => {
                    let task = intent.task.clone();
                    facts.commit(&task).announced = Some(intent);
                }
                Body::CommitDone(done) => {
                    *facts.commit(&done.task) = LastCommit {
                        made: Some(done.oid),
                        announced: None,
                    };
                }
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
                | Body::FindingRecorded(_)
                | Body::RunPhase(_)
                | Body::Usage(_)
                | Body::RateLimit(_)
                | Body::RunStall(_)
                | Body::BudgetCrossing(_)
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

/// Reads the stored report of each of `wanted` from the state stream of
/// `state`, the last one of a Run that has several. A report whose blob cannot
/// be read is logged and left out.
///
/// # Errors
///
/// Returns the store's refusal of the stream and [`RecoveryError::Joined`]
/// when the read panicked.
async fn read_reports(
    state: &RepoState,
    wanted: BTreeSet<RunKey>,
) -> Result<BTreeMap<String, AgentReport>, RecoveryError> {
    let mut reports = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(reports);
    }
    let log = state.repo().runtime_path(RuntimeKind::Log);
    let blobs = state.repo().runtime_path(RuntimeKind::Blobs);
    tokio::task::spawn_blocking(move || {
        eawf_store::log::replay_state(&log, |record| {
            let stored = match record.payload {
                Payload::Inline(Body::RunReport(stored)) => *stored,
                // Only a report over the cap of a record is one.
                Payload::Blob {
                    kind: Kind::RunReport,
                    blob,
                } => {
                    let read = eawf_store::blob::read(&blobs, &blob)
                        .map_err(|error| error.to_string())
                        .and_then(|body| {
                            serde_json::from_slice::<RunReport>(&body)
                                .map_err(|error| error.to_string())
                        });
                    match read {
                        Ok(stored) => stored,
                        Err(error) => {
                            tracing::error!(%error, "a stored report was not read");
                            return;
                        }
                    }
                }
                Payload::Inline(_) | Payload::Blob { .. } => return,
            };
            if wanted.contains(&stored.run) {
                reports.insert(stored.run.to_string(), stored.report);
            }
        })
        .map(|()| reports)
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
    /// In the worktree, which this recovery did not begin to reset. The patch
    /// it wrote may lack what was changed since.
    Found(Saved),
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

impl Saved {
    /// Adds the patches of earlier recoveries, if any, to `text`.
    fn name_earlier(&self, text: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.earlier.is_empty() {
            return Ok(());
        }
        let earlier = files(&self.earlier);
        write!(text, "; an earlier start saved what it found in {earlier}")
    }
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
                saved.name_earlier(text)
            }
            Self::Found(saved) => {
                write!(
                    text,
                    "nothing was reset, and the worktree holds the work with every later change, which may be nowhere else; {} has it as it was before",
                    saved.patch.display()
                )?;
                saved.name_earlier(text)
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
    /// The last commit of the Task the records name.
    target: Option<&'a ObjectId>,
    /// The commit the hub announced after that one, if any.
    announced: Option<&'a CommitIntent>,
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
/// resets the worktree and its Task branch to the last commit of the Task
/// the records name, or to the point where the Task branch left the branch it
/// is named after when they name none. That commit is the head of the Task
/// branch when it is the one `announced`, as a hub may have stopped between
/// the commit and its record, and `target` otherwise. When the branch it left
/// is gone, the commit the main checkout `main` has checked out stands for it.
/// When git cannot read the commit of the records or of that branch, nothing
/// is changed.
///
/// The worktree's pointer files are checked first, and its HEAD must name
/// the Task branch. The reset rewrites the index and the files with
/// `read-tree`, which moves no ref, and moves the Task branch by its full
/// name, so no other branch can move whatever the worktree's HEAD says.
/// The branch moves last. The patch applies to the commit of the reset, so it
/// holds the commits of the branch after that one as well, which no record
/// names.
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
        announced,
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
    let is_announced = match announced {
        Some(intent) => {
            crate::jail::commit::is_announced(main, intent, &current).map_err(|error| {
                if let CommitError::Git(error) = error {
                    unsaved("git cat-file", error)
                } else {
                    Unsaved::failed(&error)
                }
            })?
        }
        None => false,
    };
    let target = match target {
        _ if is_announced => current.clone(),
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
    saved.push_str(ENDS);
    saved.push_str(NO_FILTERS);
    saved.push('\n');
    let bytes = [saved.as_bytes(), &diff, END.as_bytes()].concat();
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
    let found = || Work::Found(reset.saved.clone());
    let now = git(&reset.tree, &[&PATCH[..], &[&reset.target]].concat())
        .map_err(|error| error.whose_work_is(found()))?;
    if now != diff {
        let error = Unsaved::failed(&"the files changed after they were saved");
        return Err(error.whose_work_is(found()));
    }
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

/// What a patch says of the repository's filters.
const NO_FILTERS: &str = "No git filter was run: each file is below as it stood in the worktree. Apply this with the repository's filters turned off.\n";

/// The last line of every patch. git passes over it.
const END: &str = "End of the saved work.\n";

/// What the heading of a patch says of [`END`], which tells a patch that was
/// cut off from one of a version that did not write that line. It is above
/// [`NO_FILTERS`], the last line of the heading.
const ENDS: &str = "The last line of this file is \"End of the saved work.\".\n";

/// Saves what `strays` holds of the files of `task`, which its worktree loses
/// when it starts over after the Run `run`, among the patches of that Run in
/// `folder`. One that an earlier call wrote is not written again.
///
/// Returns every patch there is of that Run.
///
/// # Errors
///
/// Returns why a patch cannot be read or written.
pub(crate) fn save_strays(
    folder: &Path,
    (task, run): (&TaskKey, &RunKey),
    strays: &Strays,
) -> Result<Vec<PathBuf>, String> {
    let first = folder.join(format!("{run}.patch"));
    for (what, diff) in [
        ("Changes to the files", &strays.changed),
        ("Staged versions, unlike the files,", &strays.staged),
    ] {
        if diff.is_empty() {
            continue;
        }
        let heading = format!(
            "{what} in the worktree of {task} that no commit had, saved before it started over after {run}. This applies to the commit {}.\n{ENDS}{NO_FILTERS}\n",
            strays.head
        );
        let bytes = [heading.as_bytes(), diff, END.as_bytes()].concat();
        let known = patches_of(&first).into_iter().map(fs::read);
        let known = known
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("a patch beside {} is not read: {error}", first.display()))?;
        if known.contains(&bytes) {
            // The call that wrote it may have been stopped before this.
            sync_folders(&first)
                .map_err(|error| format!("the folder of {}: {error}", first.display()))?;
        } else {
            write_beside(&first, &bytes).map_err(|error| error.to_string())?;
        }
    }
    Ok(patches_of(&first))
}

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
/// free one of `<name>.2.patch`, `<name>.3.patch` and so on beside it. Only the
/// hub makes these files, one at a time for each Run.
///
/// Returns the file written. It is whole, and on the disk with its name, as the
/// worktree loses next what it holds.
///
/// # Errors
///
/// Returns [`Unsaved::Failed`] when the file cannot be made, written or synced.
fn write_beside(patch: &Path, bytes: &[u8]) -> Result<PathBuf, Unsaved> {
    let mut file = patch.to_path_buf();
    let mut number = 1_u32;
    while fs::symlink_metadata(&file).is_ok() {
        number += 1;
        file = patch.with_extension(format!("{number}.patch"));
    }
    write_private(&file, bytes)
        .and_then(|()| sync_folders(&file))
        .map_err(|error| Unsaved::failed(&format!("cannot write {}: {error}", file.display())))?;
    Ok(file)
}

/// Has the system write the name of `patch` to its disk, and those of its
/// folder and of the one above, which are made for the first patch.
///
/// # Errors
///
/// Returns the system's error.
fn sync_folders(patch: &Path) -> std::io::Result<()> {
    patch.ancestors().skip(1).take(3).try_for_each(sync_names)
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

    use super::{Lost, RunMove, at_boot, recover, task_status};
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
                had_changes: false,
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
        // By the end of its author, which stored no report.
        assert_eq!(supervised::statuses(&fixture, TASK)?, ["PLANNED"]);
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
                "; ABC-0001 is FAILED, and the fix loop starts another Run of it or asks you"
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
            // The loop of its Batch is to dispatch a Task that is PLANNED.
            let moved = if is_retry { "FAILED" } else { "PLANNED" };
            assert_eq!(supervised::statuses(&fixture, TASK)?, [moved]);
            assert!(retries(&fixture, &last.parse()?)?.is_empty());
        }
        Ok(())
    }

    /// A second worker beside a process that outlived the hub would write the
    /// same worktree, whether the Run has a session to resume or not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_of_a_batch_that_may_have_a_process_waits_for_a_start_that_finds_none()
    -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        let left = |gone| -> Result<Vec<super::Interrupted>, Box<dyn Error>> {
            Ok(vec![super::Interrupted {
                run: run.clone(),
                binding: RunBinding::Task(TASK.parse()?),
                retry_of: None,
                gone,
                in_batch: true,
            }])
        };

        for _ in 0..2 {
            let mut recovered = super::Recovered::default();
            let others = super::leave_doubtful(
                &state,
                &super::Facts::default(),
                left(false)?,
                &mut recovered,
            )
            .await;

            assert!(others.is_empty());
            assert_eq!(recovered.in_doubt, std::slice::from_ref(&run));
            let told = notices_of(&fixture, run.as_str())?;
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0]["code"], "run_in_doubt");
            let text = told[0]["text"].as_str().unwrap_or_default();
            assert!(
                text.contains("could not make sure that no process"),
                "{text}"
            );
        }
        let moves = statuses(&fixture, run.as_str())?;
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert_eq!(moves[1]["status"], "INTERRUPTED");

        let mut recovered = super::Recovered::default();
        let others = super::leave_doubtful(
            &state,
            &super::Facts::default(),
            left(true)?,
            &mut recovered,
        )
        .await;

        assert_eq!(others.len(), 1, "it goes on");
        assert!(recovered.in_doubt.is_empty());
        let standing = state.read(|index| Some(index.notices(index.runs_loaded()?).len()));
        assert_eq!(standing, Some(0), "the notice is cleared");
        Ok(())
    }

    /// The commands are the ones the notice names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_in_doubt_is_cancelled_and_its_task_dispatched_by_the_operator() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        let doubtful = super::Interrupted {
            run: run.clone(),
            binding: RunBinding::Task(TASK.parse()?),
            retry_of: None,
            gone: false,
            in_batch: true,
        };
        let mut recovered = super::Recovered::default();
        super::leave_doubtful(
            &state,
            &super::Facts::default(),
            vec![doubtful],
            &mut recovered,
        )
        .await;
        let told = notices_of(&fixture, run.as_str())?;
        let text = told[0]["text"].as_str().unwrap_or_default();
        let named = "then run eawf run cancel RUN-00000001 and eawf run dispatch ABC-0001";
        assert!(text.ends_with(named), "{text}");

        let cancelled = fixture
            .control(run.as_str(), json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        let told = notices_of(&fixture, run.as_str())?;
        assert_eq!(told.len(), 2, "{told:?}");
        assert_eq!(told[1]["key"], told[0]["key"]);
        assert_eq!(told[1]["cleared"], true);
        let next = fixture.run().await?;

        assert_eq!(next, "RUN-00000002");
        assert_eq!(fixture.ended(&next).await?["status"], "COMPLETED");
        let moves = ["PLANNED", "CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
        supervised::moved_through(&fixture, TASK, &moves).await
    }

    /// The hub can stop between a cancel and the end of the notice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_next_run_of_a_task_clears_the_doubt_about_an_earlier_one_only() -> TestResult {
        for by_hand in [false, true] {
            let fixture = fixture("report").await?;
            plan_task(&fixture, "PLANNED").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            status(&state, &run, RunStatus::Cancelled, None).await?;
            let subject = super::queue::run_urn(state.project(), &run)?;
            for cause in [super::Cause::RunInDoubt, super::Cause::HubRestarted] {
                let (about, text) = (Some(subject.clone()), cause.to_string());
                super::notice::file(&state, cause, about, text).await?;
            }

            if by_hand {
                queued(&state, "RUN-00000002", TASK, None).await?;
                kill(&fixture, state).await?;
                boots(&fixture).await?;
            } else {
                assert_eq!(fixture.run().await?, "RUN-00000002");
            }

            assert_eq!(fixture.ended("RUN-00000002").await?["status"], "COMPLETED");
            let told = notices_of(&fixture, run.as_str())?;
            assert_eq!(told.len(), 3, "{by_hand}: {told:?}");
            assert_eq!(told[2]["code"], "run_in_doubt", "{by_hand}");
            assert_eq!(told[2]["cleared"], true, "{by_hand}");
        }
        Ok(())
    }

    /// Its worker would do its turn again, or another one would. Once the Run
    /// is over its Task is FAILED instead, and the fix loop asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reported_run_whose_report_cannot_be_read_waits_with_one_notice() -> TestResult {
        for left in [RunStatus::Interrupted, RunStatus::Completed] {
            let fixture = fixture("report").await?;
            plan_task(&fixture, "RUNNING").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            session(&state, &run).await?;
            let dispatched = super::BatchStepDone::Dispatched(super::DispatchedRef {
                provider_session: String::new(),
                head: None,
                had_changes: false,
            });
            let reported = super::BatchStepDone::Reported(super::ReportedRef {
                verdict: super::stored_verdict(eawf_model::worker::Verdict::Pass),
            });
            for step in [dispatched, reported] {
                let (task, of) = (Some(TASK.parse()?), Some(run.clone()));
                journal::append(&state, "BAT-0001".parse()?, task, of, step).await?;
            }
            if left == RunStatus::Completed {
                status(&state, &run, left, None).await?;
            }
            kill(&fixture, state).await?;

            for _ in 0..2 {
                boots(&fixture).await?;
                let moves = statuses(&fixture, run.as_str())?;
                let last = moves.last().ok_or("no status")?;
                assert_eq!(last["status"], json!(left), "{moves:?}");
                assert_eq!(moves.len(), 2, "{moves:?}");
                let told = notices_of(&fixture, run.as_str())?;
                let of_task = supervised::statuses(&fixture, TASK)?;
                let errors = fixture.of("run.error", run.as_str())?;
                if left == RunStatus::Completed {
                    assert_eq!(of_task, ["FAILED"]);
                    assert!(told.is_empty(), "{told:?}");
                    assert_eq!(errors.len(), 1, "{errors:?}");
                    assert_eq!(errors[0]["code"], "report_unreadable");
                } else {
                    assert!(of_task.is_empty() && errors.is_empty(), "{of_task:?}");
                    assert_eq!(told.len(), 1, "{told:?}");
                    assert_eq!(told[0]["code"], "run_in_doubt");
                }
                let state = self::state(&fixture).await?;
                kill(&fixture, state).await?;
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gate_an_earlier_hub_left_ends_before_recovery_runs_the_gates() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &run, RunStatus::Completed, None).await?;
        let path = state.repo().worktree("abc-0001");
        let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
        let sha = git(&tree.path, &["rev-parse", "HEAD"])?;
        let files = git(&tree.path, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &files).await?;
        let instance = &fixture.hub.workers.instance;
        let scope = eawf_jail::scope_unit(instance, state.project(), &run, 1);
        let mut survivor = survivor(&scope).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await?;
        assert!(
            survivor.child.try_wait()?.is_some(),
            "the old gate still runs"
        );
        let project = "ABC".parse()?;
        let held = || {
            let all = &fixture.hub.workers.recovering;
            Ok::<_, Box<dyn Error>>(all.holds(&project, &TASK.parse()?))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while held()? {
            assert!(
                std::time::Instant::now() < deadline,
                "recovery keeps the Task"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_of_a_repository_that_opens_late_waits_with_a_notice_until_a_restart()
    -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        kill(&fixture, state).await?;
        let (git_dir, away) = (fixture.main.join(".git"), fixture.main.join("git-away"));
        fs::rename(&git_dir, &away)?;
        boots(&fixture).await?;
        fs::rename(&away, &git_dir)?;

        let text = one_notice(&fixture, "not_recovered").await?;
        assert!(text.ends_with("run eawf hub restart"), "{text}");
        assert_eq!(statuses(&fixture, run.as_str())?.len(), 1);

        let state = self::state(&fixture).await?;
        kill(&fixture, state).await?;
        boots(&fixture).await?;
        let mut told = of_kind(&fixture, "notice")?;
        told.retain(|notice| notice["data"]["code"] == "not_recovered");
        assert_eq!(told.len(), 2, "{told:?}");
        assert_eq!(told[1]["data"]["cleared"], true);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_between_the_end_of_a_lost_run_and_the_move_of_its_task_is_repaired()
    -> TestResult {
        for is_retry in [false, true] {
            let fixture = fixture("sleep").await?;
            plan_task(&fixture, "RUNNING").await?;
            let state = state(&fixture).await?;
            let mut last = launched(&state, "RUN-00000001", TASK).await?;
            if is_retry {
                failed(&state, &last, super::RunExitClass::Crash).await?;
                let retry = queued(&state, "RUN-00000002", TASK, Some(&last)).await?;
                open(&state, &retry, TASK).await?;
                status(&state, &retry, RunStatus::Running, None).await?;
                last = retry;
            }
            failed(&state, &last, super::RunExitClass::HubRestart).await?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let moved = if is_retry { "FAILED" } else { "PLANNED" };
            assert_eq!(supervised::statuses(&fixture, TASK)?, [moved]);
            assert!(retries(&fixture, &last)?.is_empty());
        }
        Ok(())
    }

    /// Writes the report of `run` with `verdict` and no changed path.
    async fn reports(state: &RepoState, run: &RunKey, verdict: &str) -> TestResult {
        let report = json!({
            "verdict": verdict, "criteria": [], "changed_paths": [], "artifacts": [],
            "followups": [], "summary": "s", "question_set": null,
        });
        let stored = super::RunReport {
            run: run.clone(),
            report: serde_json::from_value(report)?,
        };
        write(state, Body::RunReport(Box::new(stored))).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stored_report_that_says_fail_makes_the_task_failed() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        reports(&state, &run, "fail").await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(fixture.ended(run.as_str()).await?["status"], "COMPLETED");
        assert_eq!(supervised::statuses(&fixture, TASK)?, ["FAILED"]);
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
        Ok(())
    }

    #[test]
    fn the_last_step_of_a_task_counts_for_its_own_run_only() -> TestResult {
        let (task, run): (TaskKey, RunKey) = (TASK.parse()?, "RUN-00000001".parse()?);
        let reported = BatchStepDone::Reported(ReportedRef {
            verdict: Verdict::Pass,
        });
        let facts = super::Facts {
            steps: vec![super::BatchStep {
                batch: "BAT-0001".parse()?,
                task: Some(task.clone()),
                run: Some(run.clone()),
                step: reported.clone(),
                at: serde_json::from_value(json!("2026-12-31T00:00:00.000Z"))?,
            }],
            ..super::Facts::default()
        };
        assert_eq!(facts.last_step(&task, &run), Some(&reported));
        assert_eq!(facts.last_step(&task, &"RUN-00000002".parse()?), None);
        assert_eq!(facts.last_step(&OTHER_TASK.parse()?, &run), None);
        Ok(())
    }

    /// The Task landed before its second Run, whose steps the journal refuses.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_that_cannot_be_repaired_keeps_no_other_from_it() -> TestResult {
        let fixture = fixture("report").await?;
        let tasks = [(TASK, "src"), (OTHER_TASK, "docs")].map(|(key, claim)| {
            let mut task = supervised::planned(key, &[claim]);
            task["status"] = json!("RUNNING");
            task
        });
        supervised::plan(&fixture, &tasks).await?;
        let state = state(&fixture).await?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &first, RunStatus::Completed, None).await?;
        let sha = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let tree = git(&fixture.main, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &first, &sha, &tree).await?;
        let gated = json!({"commit": sha, "passed": true});
        let landed = json!({"sha": sha, "source": sha, "onto": sha});
        for step in [
            BatchStepDone::Gated(serde_json::from_value(gated)?),
            BatchStepDone::Landed(serde_json::from_value(landed)?),
        ] {
            let (task, of) = (Some(TASK.parse()?), Some(first.clone()));
            journal::append(&state, "BAT-0001".parse()?, task, of, step).await?;
        }
        let second = launched(&state, "RUN-00000002", TASK).await?;
        reports(&state, &second, "pass").await?;
        status(&state, &second, RunStatus::Completed, None).await?;
        let other = launched(&state, "RUN-00000003", OTHER_TASK).await?;
        status(&state, &other, RunStatus::Cancelled, None).await?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert!(supervised::statuses(&fixture, TASK)?.is_empty());
        assert_eq!(supervised::statuses(&fixture, OTHER_TASK)?, ["PLANNED"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_of_a_batch_that_is_over_is_not_repaired() -> TestResult {
        use eawf_model::status::{BatchStatus, MilestoneStatus};
        use eawf_store::record::{EntityStatusSet, Moved, StatusMove};
        let batch = |to| {
            let (key, from) = ("BAT-0001".parse()?, BatchStatus::Active);
            Ok::<_, Box<dyn Error>>(StatusMove::Batch(Moved { key, from, to }))
        };
        let milestone = StatusMove::Milestone(Moved {
            key: "MLS-0001".parse()?,
            from: MilestoneStatus::Active.try_into()?,
            to: MilestoneStatus::Cancelled.try_into()?,
        });
        let ends = [
            batch(BatchStatus::Completed)?,
            batch(BatchStatus::Cancelled)?,
            milestone,
        ];
        for (at, entity) in ends.into_iter().enumerate() {
            let fixture = fixture("report").await?;
            plan_task(&fixture, "RUNNING").await?;
            let state = state(&fixture).await?;
            let run = launched(&state, "RUN-00000001", TASK).await?;
            status(&state, &run, RunStatus::Cancelled, None).await?;
            let request = RequestStamp::new("step", "over", &json!({}))?;
            let over = EntityStatusSet { request, entity };
            write(&state, Body::EntityStatus(over)).await?;
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert!(supervised::statuses(&fixture, TASK)?.is_empty(), "{at}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_changed_worktree_of_a_running_audit_goes_with_its_hub() -> TestResult {
        for is_gone in [true, false] {
            let fixture = fixture("report").await?;
            plan_task(&fixture, "READY_TO_INTEGRATE").await?;
            let state = state(&fixture).await?;
            let run: RunKey = "RUN-00000001".parse()?;
            let audit = crate::scheduler::audit::AUDIT;
            write(
                &state,
                Body::EntityCreated(EntityCreated {
                    request: RequestStamp::new(audit, "audit", &json!({}))?,
                    entity: EntityRow::Run(RunRecord {
                        key: run.clone(),
                        binding: RunBinding::Task(TASK.parse()?),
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
            status(&state, &run, RunStatus::Running, None).await?;
            let branch = git(&fixture.main, &["symbolic-ref", "--short", "HEAD"])?;
            let head = git(&fixture.main, &["rev-parse", "HEAD"])?;
            let milestone = "feature/abc-v0.1";
            if branch != milestone {
                git(&fixture.main, &["branch", "--force", milestone, &head])?;
            }
            let path = state.repo().worktree("audit-bat-0001");
            eawf_git::worktree::make_audit(&fixture.main, &path, milestone, &head)?;
            fs::write(path.join("left"), "by a gate\n")?;
            if !is_gone {
                let one = super::Interrupted {
                    run,
                    binding: RunBinding::Task(TASK.parse()?),
                    retry_of: None,
                    gone: false,
                    in_batch: false,
                };
                super::end_review(&fixture.hub, &state, &one).await;
                assert!(path.join("left").exists());
                continue;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            assert!(!path.exists());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proved_work_in_a_redirected_worktree_is_refused_once() -> TestResult {
        type Change = dyn Fn(&Path, &Path) -> TestResult;
        let changes: [&Change; 4] = [
            &|_, git_dir| Ok(fs::write(git_dir.join("commondir"), "/elsewhere\n")?),
            &|tree, _| Ok(fs::write(tree.join(".git"), "gitdir: /elsewhere\n")?),
            &|_, git_dir| fifo(&git_dir.join("HEAD")),
            &|_, git_dir| fifo(&git_dir.join("index")),
        ];
        for (at, change) in changes.iter().enumerate() {
            let fixture = fixture("report").await?;
            let run = committed(&fixture, RunStatus::Completed, |tree| {
                change(&tree.path, &tree.git_dir)
            })
            .await?;

            boots(&fixture).await?;

            supervised::moved_through(&fixture, TASK, &["FAILED"]).await?;
            let errors = fixture.of("run.error", run.as_str())?;
            assert_eq!(errors.len(), 1, "{at}: {errors:?}");
            assert_eq!(errors[0]["code"], "worktree_redirected", "{at}");
            let notices = of_kind(&fixture, "notice")?;
            assert_eq!(notices.len(), 1, "{at}: {notices:?}");
            let text = notices[0]["data"]["text"].as_str().unwrap_or_default();
            assert!(text.starts_with("worktree_redirected: "), "{at}: {text}");
            assert!(!text.contains("tries again"), "{at}: {text}");
        }
        Ok(())
    }

    /// Has a hub stop after the commit of the fixture's Task, with its Run in
    /// `status`, and then `change` the worktree.
    async fn committed(
        fixture: &Fixture,
        found: RunStatus,
        change: impl FnOnce(&eawf_git::worktree::TaskWorktree) -> TestResult,
    ) -> Result<RunKey, Box<dyn Error>> {
        plan_task(fixture, "RUNNING").await?;
        let state = state(fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        if found != RunStatus::Running {
            status(&state, &run, found, None).await?;
        }
        let path = state.repo().worktree("abc-0001");
        let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
        let sha = git(&tree.path, &["rev-parse", "HEAD"])?;
        let files = git(&tree.path, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &files).await?;
        change(&tree)?;
        kill(fixture, state).await?;
        Ok(run)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_committed_run_without_a_readable_report_starts_no_worker() -> TestResult {
        for found in [RunStatus::Running, RunStatus::Interrupted] {
            let fixture = fixture("report").await?;
            let run = committed(&fixture, found, |_| Ok(())).await?;

            boots(&fixture).await?;

            supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await?;
            assert!(fixture.of("run.launch", run.as_str())?.is_empty());
            let moves: Vec<Value> = statuses(&fixture, run.as_str())?
                .into_iter()
                .map(|moved| moved["status"].clone())
                .collect();
            // An INTERRUPTED Run completes through RUNNING only.
            let expected: &[&str] = if found == RunStatus::Running {
                &["RUNNING", "COMPLETED"]
            } else {
                &["RUNNING", "INTERRUPTED", "RUNNING", "COMPLETED"]
            };
            assert_eq!(moves, expected);
            assert!(notices_of(&fixture, run.as_str())?.is_empty());
        }
        Ok(())
    }

    /// Has a hub stop right after the last of `steps` of the fixture's Task,
    /// which is in `status`, with the notice that its gates gave no result.
    async fn stopped_with_a_notice(
        fixture: &Fixture,
        status: &str,
        steps: &[(&str, Value)],
    ) -> TestResult {
        plan_task(fixture, status).await?;
        let state = state(fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        self::status(&state, &run, RunStatus::Completed, None).await?;
        let sha = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let tree = git(&fixture.main, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &tree).await?;
        let subject = crate::scheduler::queue::task_urn(state.project(), &TASK.parse()?)?;
        let (cause, text) = (super::Cause::GatesNotRun, "it waits".to_owned());
        super::file_once(&state, cause, Some(subject), text).await;
        for (name, of) in steps {
            let (task, run) = (Some(TASK.parse()?), Some(run.clone()));
            let (step, task, run) = match *name {
                "gated" => (
                    BatchStepDone::Gated(serde_json::from_value(of.clone())?),
                    task,
                    run,
                ),
                "landed" => (
                    BatchStepDone::Landed(serde_json::from_value(of.clone())?),
                    task,
                    run,
                ),
                _ => (
                    BatchStepDone::Audited(serde_json::from_value(of.clone())?),
                    None,
                    None,
                ),
            };
            journal::append(&state, "BAT-0001".parse()?, task, run, step).await?;
        }
        kill(fixture, state).await
    }

    /// Whether the last of the fixture's notices says that it is over.
    fn is_cleared(fixture: &Fixture) -> Result<bool, Box<dyn Error>> {
        let notices = of_kind(fixture, "notice")?;
        Ok(notices.last().ok_or("no notice")?["data"]["cleared"] == true)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_notice_of_gates_that_passed_before_a_stop_is_cleared() -> TestResult {
        let fixture = fixture("report").await?;
        let sha = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let gated = json!({"commit": sha, "passed": true});
        stopped_with_a_notice(&fixture, "RUNNING", &[("gated", gated)]).await?;

        boots(&fixture).await?;

        supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await?;
        assert!(is_cleared(&fixture)?);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_notice_of_gates_an_audit_ran_before_a_stop_is_cleared() -> TestResult {
        let fixture = fixture("report").await?;
        let sha = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let audited = json!({
            "audit_run": "RUN-00000002", "verdict": "pass", "round": 1, "commit": sha, "failed": [],
        });
        let steps = [
            ("gated", json!({"commit": sha, "passed": true})),
            ("landed", json!({"sha": sha, "source": sha, "onto": sha})),
            ("audited", audited),
        ];
        stopped_with_a_notice(&fixture, "COMPLETED", &steps).await?;

        boots(&fixture).await?;
        crate::scheduler::batch::at_boot(&fixture.hub).await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let is_over = || {
            let all = eawf_store::committed::read(&supervised::repo_at(&fixture.main))?.state;
            Ok::<_, Box<dyn Error>>(all.iter().any(|record| {
                matches!(
                    &record.payload,
                    eawf_store::record::Payload::Inline(Body::EntityStatus(set))
                        if matches!(&set.entity, eawf_store::record::StatusMove::Batch(moved)
                            if moved.to == eawf_model::status::BatchStatus::Completed)
                )
            }))
        };
        while !is_over()? {
            assert!(std::time::Instant::now() < deadline, "the Batch stays");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(is_cleared(&fixture)?);
        Ok(())
    }

    /// The worktree is kept by this hub, then by a git of an earlier one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn work_in_a_held_worktree_is_finished_once_it_is_free() -> TestResult {
        for is_own in [true, false] {
            let fixture = fixture("report").await?;
            let run = committed(&fixture, RunStatus::Completed, |_| Ok(())).await?;
            let path = supervised::repo_at(&fixture.main).worktree("abc-0001");
            let own = is_own.then(|| eawf_git::hold(&path)).transpose()?;
            let other = if is_own {
                None
            } else {
                let lock = fs::File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(path.with_file_name("abc-0001.git-lock"))?;
                lock.lock_shared()?;
                Some(lock)
            };

            boots(&fixture).await?;

            let text = one_notice(&fixture, "gates_not_run").await?;
            assert!(text.ends_with("it tries again by itself"), "{text}");
            let project = "ABC".parse()?;
            // So the hub does not end as idle meanwhile.
            assert!(fixture.hub.workers.is_live(&project, &run));
            assert!(supervised::statuses(&fixture, TASK)?.is_empty());
            drop((own, other));
            supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await?;
            let notices = of_kind(&fixture, "notice")?;
            let last = &notices.last().ok_or("no notice")?["data"];
            assert_eq!(last["cleared"], true, "{notices:?}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_that_cannot_have_its_folder_yet_is_made_later() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        reports(&state, &run, "pass").await?;
        status(&state, &run, RunStatus::Completed, None).await?;
        kill(&fixture, state).await?;
        let homes = &fixture.hub.workers.runs;
        let _ = fs::remove_dir_all(homes);
        fs::write(homes, "in the way")?;

        boots(&fixture).await?;

        let text = one_notice(&fixture, "gates_not_run").await?;
        assert!(text.ends_with("it tries again by itself"), "{text}");
        fs::remove_file(homes)?;
        supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await
    }

    /// The end of a Run moves its Task only when no other Run goes on, and a
    /// Task is given back only without a Run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_with_another_run_at_work_is_not_planned_again() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let first = launched(&state, "RUN-00000001", TASK).await?;
        launched(&state, "RUN-00000002", TASK).await?;
        let alone = state.mutating().await;
        task_status::follow(&state, &alone, &first, RunMove::Lost).await?;
        task_status::give_back(&state, &alone, &TASK.parse()?).await?;
        assert!(supervised::statuses(&fixture, TASK)?.is_empty());
        Ok(())
    }

    /// Only a Run that never started may leave no patch and still have been lost.
    #[test]
    fn the_patch_before_a_run_that_was_not_lost_is_not_looked_for() -> TestResult {
        let folder = tempfile::tempdir()?;
        let (first, second): (RunKey, RunKey) = ("RUN-00000001".parse()?, "RUN-00000002".parse()?);
        let patch = folder.path().join("RUN-00000001.patch");
        fs::write(&patch, "diff --git of a file\n")?;
        let found = |has_started| {
            let earlier = [(true, first.clone()), (has_started, second.clone())];
            super::last_saved(folder.path(), &earlier)
        };
        assert_eq!(found(true), None);
        assert_eq!(found(false), Some((first.clone(), vec![patch])));
        Ok(())
    }

    #[test]
    fn a_saved_patch_has_the_work_of_each_path_it_names() -> TestResult {
        let folder = tempfile::tempdir()?;
        let patch = folder.path().join("RUN-00000001.patch");
        let is_src = |path: Option<&str>| path.is_none_or(|path| path.starts_with("src/"));
        for (text, expected) in [
            (super::NO_FILTERS, false),
            (
                "diff --git a/stray b/stray\n+diff --git a/src/a b/src/a\n",
                false,
            ),
            (
                "diff --git a/stray b/stray\ndiff --git a/src/a b/src/a\n",
                true,
            ),
            ("diff --git a/src/a b b/src/a b\n", true),
            // A path that git quoted or renamed may be one.
            ("diff --git \"a/\\303\\244\" \"b/\\303\\244\"\n", true),
            ("diff --git a/stray b/other\n", true),
        ] {
            fs::write(&patch, text)?;
            assert_eq!(super::changes(&patch, is_src), expected, "{text}");
        }
        assert!(super::changes(&folder.path().join("none"), is_src));
        Ok(())
    }

    /// A loss of power can leave a file empty or short of its end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saved_patch_that_is_cut_off_is_never_taken_for_no_change() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let patch = fixture.main.with_file_name("saved.patch");
        stepped
            .save(&fixture.main, &patch)
            .map_err(|error| error.to_string())?;
        let whole = fs::read(&patch)?;
        assert!(super::is_whole(&patch)?);
        assert!(super::changes(&patch, |_| true));

        for length in 0..whole.len() - 1 {
            fs::write(&patch, &whole[..length])?;

            assert!(!super::is_whole(&patch)?, "the first {length} bytes");
            assert!(super::changes(&patch, |_| false), "{length}");
        }
        Ok(())
    }

    /// The patch is there some git calls before the reset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_made_after_the_patch_stays_and_no_text_says_to_reset_it() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let stepped = Stepped::new(&fixture, &state)?;
        let patch = fixture.main.with_file_name("saved.patch");
        // To write this one to the patch and compare it takes longer than the
        // thread below needs, and git comes to `dirty.txt` only after it.
        let long = "a line of a long file\n".repeat(1_000_000);
        fs::write(stepped.tree.path.join("big.txt"), long)?;
        let (saved, file) = (patch.clone(), stepped.tree.path.join("dirty.txt"));
        let edits = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !saved.exists() && std::time::Instant::now() < deadline {
                std::hint::spin_loop();
            }
            fs::write(file, "a late edit\n")
        });

        let refused = stepped.save(&fixture.main, &patch);

        edits.join().map_err(|_| "no edit")??;
        let root = &stepped.tree.path;
        assert_eq!(fs::read_to_string(root.join("dirty.txt"))?, "a late edit\n");
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, stepped.step);
        let error = refused.err().ok_or("it was reset")?;
        assert!(error.keeps_the_worktree());
        let mark = fs::read_to_string(root.with_file_name("abc-0001.left"))?;
        assert!(mark.contains("abc-0001.left and dispatch"), "{mark}");
        for text in [error.to_string(), mark] {
            assert!(text.contains("changed after they were saved"), "{text}");
            assert!(text.contains("nothing was reset"), "{text}");
            assert!(text.contains(&*patch.to_string_lossy()), "{text}");
            assert!(!text.contains("git reset"), "{text}");
            assert!(!text.contains("in part"), "{text}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saved_patch_that_is_cut_off_is_told_to_the_worker_and_the_operator() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "PLANNED").await?;
        let state = state(&fixture).await?;
        lost_with_a_patch(&state, "RUN-00000001", TASK).await?;
        let patch = state_patch(&fixture.main, "RUN-00000001");
        fs::write(&patch, "")?;

        let told = prompt(&fixture, &state).await?;

        assert!(told.contains("cannot be read"), "{told}");
        assert!(!told.contains("eawf-saved.patch"), "{told}");
        let notices = notices_of(&fixture, "RUN-00000001")?;
        assert_eq!(notices.len(), 1, "{notices:?}");
        let text = notices[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("it is empty or cut off"), "{text}");
        assert!(text.ends_with(&*patch.to_string_lossy()), "{text}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_batch_of_a_repository_that_opens_late_goes_on() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "PLANNED").await?;
        let state = state(&fixture).await?;
        kill(&fixture, state).await?;
        let (git_dir, away) = (fixture.main.join(".git"), fixture.main.join("git-away"));
        fs::rename(&git_dir, &away)?;
        boots(&fixture).await?;
        crate::scheduler::batch::at_boot(&fixture.hub).await;

        fs::rename(&away, &git_dir)?;

        supervised::moved_through(&fixture, TASK, &["CLAIMED", "RUNNING"]).await?;
        assert!(of_kind(&fixture, "notice")?.is_empty());
        Ok(())
    }

    /// A Task worktree and the patches of two Runs that were lost.
    struct Patched {
        fixture: Fixture,
        path: std::path::PathBuf,
        patches: Vec<std::path::PathBuf>,
        /// Where the worker is to find them.
        copy: std::path::PathBuf,
    }

    impl Patched {
        async fn new() -> Result<Self, Box<dyn Error>> {
            let fixture = fixture("report").await?;
            let path = state(&fixture).await?.repo().worktree("abc-0001");
            let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
            let patches = ["first", "second"].map(|name| fixture.main.with_file_name(name));
            for patch in &patches {
                fs::write(patch, format!("diff --git {}\n", patch.display()))?;
            }
            Ok(Self {
                copy: tree.git_dir.join("eawf-saved.patch"),
                patches: patches.to_vec(),
                fixture,
                path,
            })
        }

        fn offer(&self, patches: &[std::path::PathBuf]) -> Result<Option<Lost>, Box<dyn Error>> {
            let task = TASK.parse()?;
            Ok(super::offer_patch(
                &self.fixture.main,
                &self.path,
                &task,
                patches,
            )?)
        }

        /// Checks that the worker is given both patches in a file of its own.
        fn is_offered(&self) -> TestResult {
            let offered = self.offer(&self.patches)?;
            assert_eq!(offered, Some(Lost::Saved(self.copy.clone())));
            let [first, second] = [0, 1].map(|at| self.patches[at].display().to_string());
            assert!(fs::symlink_metadata(&self.copy)?.is_file());
            assert_eq!(
                fs::read_to_string(&self.copy)?,
                format!("diff --git {first}\ndiff --git {second}\n")
            );
            Ok(())
        }
    }

    /// Writes that `run` of `task` was lost with its hub and its work saved.
    async fn lost_with_a_patch(state: &RepoState, run: &str, task: &str) -> TestResult {
        let key = launched(state, run, task).await?;
        failed(state, &key, super::RunExitClass::HubRestart).await?;
        state.repo().runtime(eawf_layout::RuntimeKind::Recovery)?;
        let patch = state_patch(&state.repo().main_root, run);
        Ok(fs::write(patch, format!("diff --git of {run}\n"))?)
    }

    /// The packet of the next Run of the fixture's Task.
    async fn prompt(fixture: &Fixture, state: &RepoState) -> Result<String, Box<dyn Error>> {
        let (task, run) = (TASK.parse()?, "RUN-00000009".parse()?);
        let start = crate::ops::dispatch::start_for(&fixture.hub, state, &task, run, true).await;
        Ok(start.map_err(|_| "the Run cannot start")?.prompt)
    }

    /// An earlier worker can write in the folder of the copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saved_patch_is_written_through_nothing_a_worker_left_at_its_name() -> TestResult {
        let made = Patched::new().await?;
        let own = made.fixture.main.with_file_name("own");
        fs::write(&own, "mine\n")?;
        let plants: [&dyn Fn() -> TestResult; 4] = [
            &|| Ok(std::os::unix::fs::symlink(&own, &made.copy)?),
            &|| Ok(std::os::unix::fs::symlink("no-such-file", &made.copy)?),
            &|| Ok(fs::hard_link(&own, &made.copy)?),
            &|| fifo(&made.copy),
        ];
        for plant in plants {
            plant()?;

            made.is_offered()?;

            assert_eq!(fs::read_to_string(&own)?, "mine\n");
            assert!(!made.copy.with_file_name("no-such-file").exists());
            fs::remove_file(&made.copy)?;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_at_the_name_of_a_saved_patch_stays_and_the_dispatch_goes_on() -> TestResult {
        let made = Patched::new().await?;
        let kept = made.copy.join("kept");
        fs::create_dir(&made.copy)?;
        fs::write(&kept, "")?;
        assert!(made.offer(&made.patches).is_err());

        plan_task(&made.fixture, "PLANNED").await?;
        let state = state(&made.fixture).await?;
        lost_with_a_patch(&state, "RUN-00000001", TASK).await?;
        let told = prompt(&made.fixture, &state).await?;
        assert!(told.contains("No patch of its uncommitted changes is available."));
        let notices = notices_of(&made.fixture, "RUN-00000001")?;
        assert_eq!(notices.len(), 1, "{notices:?}");
        let text = notices[0]["text"].as_str().unwrap_or_default();
        let patch = state_patch(&made.fixture.main, "RUN-00000001");
        assert!(text.ends_with(&*patch.to_string_lossy()), "{text}");
        assert!(kept.exists());

        let next = made.fixture.run().await?;

        assert_eq!(made.fixture.ended(&next).await?["status"], "COMPLETED");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_copy_of_a_saved_patch_is_replaced_and_goes_when_there_is_none() -> TestResult {
        let made = Patched::new().await?;
        made.is_offered()?;
        made.is_offered()?;
        assert_eq!(git(&made.path, &["status", "--porcelain"])?, "");

        // Both together are one byte over the limit.
        let first = fs::read(&made.patches[0])?.len();
        let filled = |length| format!("diff --git {}", "x".repeat(length - 11));
        fs::write(&made.patches[1], filled(super::PATCH_MAX + 1 - first))?;
        assert_eq!(made.offer(&made.patches)?, Some(Lost::TooLarge));
        assert!(!made.copy.exists(), "no older copy is taken for it");
        fs::write(&made.patches[1], filled(super::PATCH_MAX - first))?;
        assert!(matches!(made.offer(&made.patches)?, Some(Lost::Saved(_))));

        assert_eq!(made.offer(&[])?, None);
        assert!(!made.copy.exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_packet_offers_the_saved_patch_of_its_own_task_only() -> TestResult {
        let fixture = fixture("report").await?;
        let other = supervised::planned(OTHER_TASK, &["docs"]);
        supervised::plan(&fixture, &[supervised::planned(TASK, &["src"]), other]).await?;
        let state = state(&fixture).await?;
        let task: TaskKey = TASK.parse()?;
        let path = state.repo().worktree("abc-0001");
        let tree = eawf_git::worktree::ensure(&fixture.main, &path, &task)?;
        let copy = tree.git_dir.join("eawf-saved.patch");

        lost_with_a_patch(&state, "RUN-00000001", OTHER_TASK).await?;
        // git would refuse the worktree with this link in it.
        std::os::unix::fs::symlink("no-such-file", &copy)?;
        let told = prompt(&fixture, &state).await?;
        assert!(!told.contains("interrupted"), "{told}");
        assert!(fs::symlink_metadata(&copy).is_err());

        lost_with_a_patch(&state, "RUN-00000002", TASK).await?;
        let told = prompt(&fixture, &state).await?;
        assert!(told.contains(&*copy.to_string_lossy()), "{told}");
        assert_eq!(fs::read_to_string(&copy)?, "diff --git of RUN-00000002\n");
        Ok(())
    }

    /// The commit stands on the Task branch, and only the worktree is reset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_the_records_name_stays_when_its_run_cannot_resume() -> TestResult {
        for (is_announced, is_done) in [(false, false), (true, false), (true, true)] {
            let fixture = fixture("report").await?;
            let state = state(&fixture).await?;
            let stepped = Stepped::new(&fixture, &state)?;
            launched(&state, "RUN-00000001", TASK).await?;
            let id = |name: &str| -> Result<ObjectId, Box<dyn Error>> {
                Ok(ObjectId::try_from(git(
                    &fixture.main,
                    &["rev-parse", name],
                )?)?)
            };
            if is_announced {
                let digest = eawf_store::log::sha256_hex(b"step\n");
                let intent = super::CommitIntent {
                    task: TASK.parse()?,
                    worktree: serde_json::from_value(json!("trees/abc-0001"))?,
                    base_head: id(&stepped.base)?,
                    tree: id(&format!("{}^{{tree}}", stepped.step))?,
                    message_sha256: format!("sha256:{digest}").try_into()?,
                };
                write(&state, Body::CommitIntent(intent)).await?;
            }
            if is_done {
                let done = eawf_store::record::CommitDone {
                    task: TASK.parse()?,
                    oid: id(&stepped.step)?,
                };
                write(&state, Body::CommitDone(done)).await?;
            }
            kill(&fixture, state).await?;

            boots(&fixture).await?;

            let case = format!("announced {is_announced}, done {is_done}");
            let kept = if is_announced {
                &stepped.step
            } else {
                &stepped.base
            };
            let root = &stepped.tree.path;
            assert_eq!(&git(root, &["rev-parse", "HEAD"])?, kept, "{case}");
            assert_eq!(git(root, &["status", "--porcelain"])?, "", "{case}");
        }
        Ok(())
    }

    /// Nothing else would look at the plan before an operator does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repository_that_opens_after_the_boot_gets_what_its_plan_is_owed() -> TestResult {
        let fixture = fixture("report").await?;
        let track = ["eawf", "://ABC/track/TRK-CORE"].concat();
        fixture
            .call(
                "domain.track.create",
                json!({
                    "urn": track,
                    "expected_revision": 0,
                    "idempotency_key": "track",
                    "actor": "operator:OP-0001",
                    "spec": {"key": "TRK-CORE", "name": "Core"},
                }),
            )
            .await?;
        let state = state(&fixture).await?;
        let proposal = supervised::dispatch_guards::proposal("PRV-0001", None, &[]);
        write(
            &state,
            Body::PlanSubmitted(eawf_store::record::PlanSubmitted {
                request: RequestStamp::new("submit", "first", &json!({}))?,
                status: eawf_model::status::PlanRevisionStatus::Validated,
                proposal: Box::new(serde_json::from_value(proposal)?),
            }),
        )
        .await?;
        kill(&fixture, state).await?;
        let (git_dir, away) = (fixture.main.join(".git"), fixture.main.join("git-away"));
        fs::rename(&git_dir, &away)?;

        boots(&fixture).await?;

        assert!(of_kind(&fixture, "notice")?.is_empty());
        fs::rename(&away, &git_dir)?;
        // It adds no Batch, so it gets a notice in place of its question.
        let text = one_notice(&fixture, "plan_not_asked").await?;
        assert!(text.starts_with("PRV-0001 is submitted"), "{text}");
        Ok(())
    }

    /// A report over the cap of a record is in a blob, and of several the last
    /// one counts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_stored_report_of_a_run_is_read_whatever_its_size() -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run: RunKey = "RUN-00000001".parse()?;
        let long = "the work ".repeat(1 << 14);
        for summary in ["first", &long] {
            let report = json!({
                "verdict": "pass", "criteria": [], "changed_paths": [], "artifacts": [],
                "followups": [], "summary": summary, "question_set": null,
            });
            let stored = super::RunReport {
                run: run.clone(),
                report: serde_json::from_value(report)?,
            };
            write(&state, Body::RunReport(Box::new(stored))).await?;
        }

        let read = super::read_reports(&state, [run.clone()].into_iter().collect()).await?;

        assert_eq!(read.len(), 1);
        assert_eq!(read[run.as_str()].summary, long);
        Ok(())
    }

    /// A dispatch makes an unfinished worktree anew while it holds the
    /// repository, so the boot is to leave it none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_whose_making_was_stopped_is_whole_once_the_hub_serves() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        launched(&state, "RUN-00000001", TASK).await?;
        let path = state.repo().worktree("abc-0001");
        let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
        let head = git(&fixture.main, &["rev-parse", "HEAD"])?;
        let started = "eawf-worktree.abc-0001.started";
        git(&fixture.main, &["config", started, &head])?;
        let lock = tree.git_dir.join("locked");
        fs::write(&lock, "eawf is making the worktree of abc-0001\n")?;
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        assert_eq!(supervised::statuses(&fixture, TASK)?, ["PLANNED"]);
        assert!(path.join(".git").is_file(), "it is made anew");
        assert!(!lock.exists(), "and is whole");
        let config = fs::read_to_string(fixture.main.join(".git/config"))?;
        assert!(!config.contains("started"), "{config}");
        Ok(())
    }

    /// The gates of an earlier call may still run in the worktree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gates_wait_for_the_others_in_their_worktree_with_one_notice() -> TestResult {
        let fixture = fixture("report").await?;
        plan_task(&fixture, "RUNNING").await?;
        let state = state(&fixture).await?;
        let run = launched(&state, "RUN-00000001", TASK).await?;
        status(&state, &run, RunStatus::Completed, None).await?;
        let path = state.repo().worktree("abc-0001");
        let tree = eawf_git::worktree::ensure(&fixture.main, &path, &TASK.parse()?)?;
        let sha = git(&tree.path, &["rev-parse", "HEAD"])?;
        let files = git(&tree.path, &["rev-parse", "HEAD^{tree}"])?;
        journal_commit(&state, &run, &sha, &files).await?;
        kill(&fixture, state).await?;
        let others = fixture.hub.workers.gated.take(&tree.path);
        assert!(others.is_some());

        boots(&fixture).await?;

        let text = one_notice(&fixture, "gates_not_run").await?;
        assert!(text.contains("it tries again by itself"), "{text}");
        tokio::time::sleep(super::AGAIN * 3).await;
        assert!(supervised::statuses(&fixture, TASK)?.is_empty());
        drop(others);
        supervised::moved_through(&fixture, TASK, &["READY_TO_INTEGRATE"]).await?;
        let gated: Vec<Value> = of_kind(&fixture, "batch.step")?
            .into_iter()
            .filter(|step| step["data"]["step"] == "gated")
            .collect();
        assert_eq!(gated.len(), 1, "{gated:?}");
        let told = of_kind(&fixture, "notice")?;
        let texts: Vec<_> = told.iter().map(|one| &one["data"]["text"]).collect();
        assert_eq!(texts.len(), 2, "it is filed once and cleared: {texts:?}");
        assert!(fixture.of("run.launch", run.as_str())?.is_empty());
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

    /// Without an answer of systemctl, a scope may still be about to start.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_that_did_not_run_leaves_the_run_in_doubt() -> TestResult {
        let run = "RUN-00000001".parse()?;
        let none = tempfile::tempdir()?;
        for (program, gone) in [("true", true), ("no-such-program", false)] {
            let stopped = eawf_layout::process::command(program)
                .stdin(std::process::Stdio::null())
                .output();
            let is_gone = super::is_gone(&run, stopped, none.path(), &[]);
            assert_eq!(is_gone, gone, "{program}");
        }
        Ok(())
    }

    /// The bus address of the hub may be wrong while the manager and the old
    /// worker live, and a scope may end by itself just before it is stopped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_stop_leaves_only_a_run_with_a_scope_in_doubt() -> TestResult {
        let run: RunKey = "RUN-00000001".parse()?;
        let instance = Instance::parse("one")?;
        let pattern = eawf_jail::scope_pattern(&instance, &"ABC".parse()?, &run);
        let scope = |run: &RunKey| -> Result<String, Box<dyn Error>> {
            let unit = eawf_jail::scope_unit(&instance, &"ABC".parse()?, run, 17);
            Ok(format!("{unit}.scope"))
        };
        let unit = scope(&run)?;
        // What systemctl prints with no bus at the address, and for a scope
        // that was unloaded after the pattern had matched it.
        for (told, status) in [
            ("Failed to connect to bus".to_owned(), 1),
            (format!("Failed to stop {unit}: Unit {unit} not loaded."), 5),
        ] {
            let cgroups = tempfile::tempdir()?;
            let slice = cgroups.path().join("user.slice/app.slice");
            fs::create_dir_all(slice.join(scope(&"RUN-00000002".parse()?)?))?;
            let is_gone = |root: &Path| -> std::io::Result<bool> {
                let stopped = eawf_layout::process::command("sh")
                    .args(["-c", &format!("echo '{told}' >&2; exit {status}")])
                    .stdin(std::process::Stdio::null())
                    .output()?;
                Ok(super::is_gone(&run, Ok(stopped), root, &[&pattern]))
            };

            assert!(is_gone(cgroups.path())?, "no scope, so no process: {told}");
            let none = cgroups.path().join("none");
            assert!(!is_gone(&none)?, "nothing is known: {told}");
            fs::create_dir(slice.join(&unit))?;
            assert!(!is_gone(cgroups.path())?, "its scope is there: {told}");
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
                announced: None,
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
                in_batch: false,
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
                        in_batch: false,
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
            announced: None,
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
    async fn a_restart_ends_an_auditor_run_and_says_that_the_next_audit_starts_another()
    -> TestResult {
        let fixture = fixture("report").await?;
        let state = state(&fixture).await?;
        let run: RunKey = "RUN-00000001".parse()?;
        let audit = crate::scheduler::audit::AUDIT;
        write(
            &state,
            Body::EntityCreated(EntityCreated {
                request: RequestStamp::new(audit, "audit", &json!({}))?,
                entity: EntityRow::Run(RunRecord {
                    key: run.clone(),
                    binding: RunBinding::Task(TASK.parse()?),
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
        kill(&fixture, state).await?;

        boots(&fixture).await?;

        not_taken_up(&fixture, &run, "CANCELLED")?;
        let errors = fixture.of("run.error", run.as_str())?;
        let message = errors[0]["message"].as_str().ok_or("no message")?;
        assert!(
            message.ends_with("; the next audit of its Batch starts another Run"),
            "{message}"
        );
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
