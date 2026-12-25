//! Recovery after an unplanned restart, run at boot before admission.
//!
//! Every hub start goes over each registered repository's Runs before it
//! serves a request, so before the scheduler admits a new Run: a Run the
//! last hub left RUNNING is marked INTERRUPTED with cause `hub_restart`;
//! each interrupted Run gets its worktree disposition; a Run with a
//! provider session resumes under its own key, and every other one fails
//! `hub_restart` and its Task is dispatched once more; each Batch loop
//! continues after its last journalled step; and one notice tells the
//! operator what a hub stop without a drain cost. A drain leaves its Runs
//! INTERRUPTED with cause `drain` and a checkpoint, so they resume and no
//! notice is filed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_git::worktree::{TaskWorktree, WorktreeError};
use eawf_layout::RuntimeKind;
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::run::{RunBinding, RunExitClass, WorktreeDisposition};
use eawf_model::status::RunStatus;
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    BatchStep, BatchStepDone, Body, EntityRow, ErrorSide, ObjectId, Payload, RunError,
    RunStatusCause, RunStatusSet,
};

use crate::journal::{self, Continuation};
use crate::notice::{self, Cause};
use crate::repo_state::RepoState;
use crate::server::Hub;
use crate::worker::exit;
use crate::worker::supervise::Start;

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
    /// The new Runs that dispatch the Tasks of the other interrupted Runs
    /// once more.
    pub dispatched: Vec<RunKey>,
    /// The interrupted Runs whose worktree was saved as a patch and reset.
    pub reset: Vec<RunKey>,
    /// Where each Batch loop not landed continues.
    pub continuations: Vec<Continuation>,
}

/// Recovers every repository of `hub`'s registry whose run stream holds a
/// segment; a repository with none never ran a Run. A repository that
/// cannot be opened or recovered is logged and left for its first
/// request, which serves it as before.
pub async fn at_boot(hub: &Arc<Hub>) {
    let entries = match hub.registry.list() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(?error, "recovery skipped: the registry cannot be read");
            return;
        }
    };
    for entry in entries {
        let repo = eawf_layout::Repo {
            main_root: entry.main_root.clone(),
            class: eawf_layout::Class::Managed,
        };
        if !has_run_segment(&repo.runtime_path(RuntimeKind::Log)) {
            continue;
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
        match recover(hub, &state).await {
            Ok(recovered) => tracing::info!(
                project = entry.code.as_str(),
                marked = recovered.marked.len(),
                resumed = recovered.resumed.len(),
                dispatched = recovered.dispatched.len(),
                reset = recovered.reset.len(),
                "recovered"
            ),
            Err(error) => {
                tracing::error!(project = entry.code.as_str(), %error, "recovery failed");
            }
        }
    }
}

/// Whether the log folder `log` holds a segment of the run stream.
fn has_run_segment(log: &Path) -> bool {
    fs::read_dir(log).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("run-"))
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
    /// The Runs that have their `known_limit` row.
    limited: BTreeSet<String>,
    /// Every journalled Batch step, in log order.
    steps: Vec<BatchStep>,
}

impl Facts {
    /// The provider session `run` resumes from: its checkpoint's, else its
    /// recorded session.
    fn session(&self, run: &RunKey) -> Option<&String> {
        self.checkpoints
            .get(run.as_str())
            .or_else(|| self.sessions.get(run.as_str()))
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
/// each Batch loop continues and files the notice of a hub restart.
///
/// The Runs that resume or are dispatched again reach the scheduler only
/// after every interrupted Run of the repository is decided and the
/// notice is filed, so no Run of it is admitted before recovery's last
/// decision. A Run whose worktree cannot be saved, or that cannot be
/// launched again, is logged and left as it is, for the next start to try
/// again.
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
    let mut recovered = Recovered::default();
    let (facts, interrupted) = {
        let alone = state.mutating().await;
        let runs = state.load_runs_locked(&alone).await?;
        let facts = read_facts(state).await?;
        let (running, mut interrupted) = state.read(|index| {
            let mut running = Vec::new();
            let mut interrupted = Vec::new();
            for (key, status) in index.runs(runs) {
                let Ok(run) = key.parse::<RunKey>() else {
                    continue;
                };
                match status {
                    RunStatus::Running => running.push(run),
                    RunStatus::Interrupted => interrupted.push(run),
                    RunStatus::Queued
                    | RunStatus::Suspended
                    | RunStatus::Completed
                    | RunStatus::Failed
                    | RunStatus::Cancelled => {}
                }
            }
            (running, interrupted)
        });
        for run in running {
            let mut set = RunStatusSet::moved(run.clone(), RunStatus::Interrupted, None);
            set.cause = Some(RunStatusCause::HubRestart);
            write(state, Body::RunStatus(set)).await?;
            recovered.marked.push(run.clone());
            interrupted.push(run);
        }
        let bindings: BTreeMap<String, RunBinding> = state.read(|index| {
            index
                .created_rows()
                .filter_map(|row| match row {
                    EntityRow::Run(run) => Some((run.key.to_string(), run.binding.clone())),
                    EntityRow::Track(_)
                    | EntityRow::Milestone(_)
                    | EntityRow::Batch(_)
                    | EntityRow::Task(_) => None,
                })
                .collect()
        });
        let interrupted: Vec<(RunKey, RunBinding)> = interrupted
            .into_iter()
            .map(|run| {
                let binding = bindings
                    .get(run.as_str())
                    .cloned()
                    .unwrap_or(RunBinding::Helper);
                (run, binding)
            })
            .collect();
        (facts, interrupted)
    };
    let instance = hub.workers.instance.clone();
    let runs: Vec<RunKey> = interrupted.iter().map(|(run, _)| run.clone()).collect();
    if let Err(error) = tokio::task::spawn_blocking(move || {
        for run in &runs {
            reap(&instance, run);
        }
    })
    .await
    {
        tracing::warn!(%error, "the reap did not finish");
    }
    #[cfg(any(windows, test))]
    if !interrupted.is_empty() {
        crate::worker::supervise::check_jail(&hub.workers, state.repo()).await;
    }
    let mut starts = Vec::new();
    for (run, binding) in interrupted {
        if let Some(start) = decide(hub, state, &facts, &run, &binding, &mut recovered).await {
            starts.push(start);
        }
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
        let text = format!(
            "the hub restarted at {}; resumed {} Runs, dispatched {} again, {} worktrees reset (patches kept)",
            now_seconds(),
            recovered.resumed.len(),
            recovered.dispatched.len(),
            recovered.reset.len(),
        );
        notice::file(state, Cause::HubRestarted, None, text)
            .await
            .map(drop)
    };
    admit(hub, state, starts).await;
    reported?;
    Ok(recovered)
}

/// Hands each Run of `starts` to the scheduler, in decision order. A Run
/// the scheduler refuses now stays queued and is logged.
async fn admit(hub: &Arc<Hub>, state: &Arc<RepoState>, starts: Vec<Start>) {
    for start in starts {
        let run = start.run.clone();
        let channels = hub.workers.register(run.clone(), state.project().clone());
        if let Err(refusal) = hub
            .scheduler
            .submit(hub, Arc::clone(state), start, channels)
            .await
        {
            tracing::info!(run = run.as_str(), ?refusal, "the Run waits for admission");
        }
    }
}

/// Stops every transient user scope of `run` under `instance` that
/// outlived the hub that launched it, so no Run resumes or is dispatched
/// again while its old process tree lives. A scope that is gone needs
/// nothing; a stop that fails is logged.
#[cfg(target_os = "linux")]
fn reap(instance: &eawf_layout::Instance, run: &RunKey) {
    let stopped = eawf_layout::process::command("systemctl")
        .args(["--user", "stop", &eawf_jail::scope_pattern(instance, run)])
        .stdin(std::process::Stdio::null())
        .output();
    match stopped {
        Ok(output) if output.status.success() => {}
        Ok(output) => tracing::warn!(
            run = run.as_str(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "the Run's scopes were not stopped"
        ),
        Err(error) => tracing::warn!(run = run.as_str(), %error, "systemctl did not start"),
    }
}

/// Off Linux no record names a Run's process tree yet, so none is reaped.
#[cfg(not(target_os = "linux"))]
const fn reap(_instance: &eawf_layout::Instance, _run: &RunKey) {}

/// Decides the interrupted Run `run`, bound as `binding`: a Task Run with
/// a provider session resumes; any other gets its worktree saved and
/// reset where it has one, fails `hub_restart`, and a Task Run's Task is
/// dispatched once more.
///
/// Returns the start of the Run that resumes or dispatches the Task once
/// more, for the scheduler; `None` when no Run is to start.
async fn decide(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    facts: &Facts,
    run: &RunKey,
    binding: &RunBinding,
    recovered: &mut Recovered,
) -> Option<Start> {
    let RunBinding::Task(task) = binding else {
        if let Err(error) = fail(state, run, WorktreeDisposition::NoWorktree).await {
            tracing::error!(run = run.as_str(), %error, "the interrupted Run was not ended");
        }
        return None;
    };
    if let Some(session) = facts.session(run)
        && let Some(start) = resume(hub, state, facts, task, run, session)
    {
        recovered.resumed.push(run.clone());
        return Some(start);
    }
    let tree = state.repo().worktree(&task.as_str().to_lowercase());
    let disposition = if tree.exists() {
        let patch = match state.repo().runtime(RuntimeKind::Recovery) {
            Ok(folder) => folder.join(format!("{run}.patch")),
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the recovery folder cannot be made");
                return None;
            }
        };
        let main = state.repo().main_root.clone();
        let target = facts.committed(task).cloned();
        let saved = {
            let (tree, task, run) = (tree.clone(), task.clone(), run.clone());
            tokio::task::spawn_blocking(move || {
                save_and_reset(&main, &tree, &task, target.as_ref(), &run, &patch)
            })
            .await
        };
        match saved {
            Ok(Ok(())) => {}
            Ok(Err(Unsaved::Redirected(file))) => {
                // A retry would be refused the same worktree, so the Task is
                // not dispatched again.
                if let Err(error) = refuse_redirected(state, run, &file).await {
                    tracing::error!(run = run.as_str(), %error, "the interrupted Run was not ended");
                }
                return None;
            }
            Ok(Err(Unsaved::Failed(error))) => {
                tracing::error!(run = run.as_str(), %error, "the worktree was not saved; it stays as it is");
                return None;
            }
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the worktree save did not finish");
                return None;
            }
        }
        recovered.reset.push(run.clone());
        WorktreeDisposition::ResetSaved
    } else {
        WorktreeDisposition::NoWorktree
    };
    if let Err(error) = fail(state, run, disposition).await {
        tracing::error!(run = run.as_str(), %error, "the interrupted Run was not ended");
        return None;
    }
    match dispatch_again(hub, state, task, run).await {
        Ok(again) => {
            recovered.dispatched.push(again.run.clone());
            Some(again)
        }
        Err(error) => {
            tracing::error!(run = run.as_str(), %error, "the Task was not dispatched again");
            None
        }
    }
}

/// Builds the start that hands the interrupted Run `run` of `task` back
/// to admission under its own key, resuming the provider session
/// `session` on the provider it opened on; its supervisor writes the
/// return to RUNNING with disposition `keep`.
///
/// Returns the start; `None` when no route of that provider can take the
/// Run now, which leaves it for a dispatch once more.
fn resume(
    hub: &Hub,
    state: &RepoState,
    facts: &Facts,
    task: &TaskKey,
    run: &RunKey,
    session: &str,
) -> Option<Start> {
    let mut start = match crate::ops::dispatch::start_for(hub, state, task, run.clone()) {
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
    Some(start)
}

/// Opens a new Run that dispatches `task` once more, retrying `failed`,
/// which ended `hub_restart`; this is the Task's one infrastructure
/// retry.
///
/// Returns the new Run's start, for the scheduler.
///
/// # Errors
///
/// Returns why no route can take the Task now or the new Run was not
/// written.
async fn dispatch_again(
    hub: &Hub,
    state: &RepoState,
    task: &TaskKey,
    failed: &RunKey,
) -> Result<Start, String> {
    let mut start = crate::ops::dispatch::start_for(hub, state, task, failed.clone())
        .map_err(|no_start| format!("{no_start:?}"))?;
    start.run = exit::open_retry(state, task, failed).await?;
    start.retry_of = Some((failed.clone(), RunExitClass::HubRestart));
    Ok(start)
}

/// Writes the end of the interrupted Run `run`: FAILED with exit class
/// `hub_restart` and the worktree disposition `disposition`.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn fail(
    state: &RepoState,
    run: &RunKey,
    disposition: WorktreeDisposition,
) -> Result<(), StoreError> {
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
    set.exit_class = Some(RunExitClass::HubRestart);
    set.worktree_disposition = Some(disposition);
    let _alone = state.mutating().await;
    write(state, Body::RunStatus(set)).await
}

/// Ends the interrupted Run `run` whose worktree pointer file `file` was
/// changed: a `run.error` with code [`WORKTREE_REDIRECTED`] naming the
/// file, then FAILED with exit class `hub_restart` and disposition `keep`,
/// the worktree left as it is for the operator.
///
/// # Errors
///
/// Returns the store's refusal of a record.
async fn refuse_redirected(state: &RepoState, run: &RunKey, file: &Path) -> Result<(), StoreError> {
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
    set.exit_class = Some(RunExitClass::HubRestart);
    set.worktree_disposition = Some(WorktreeDisposition::Keep);
    let _alone = state.mutating().await;
    write(
        state,
        Body::RunError(RunError {
            run: run.clone(),
            code: WORKTREE_REDIRECTED.to_owned(),
            class: ErrorSide::Hub,
            message: format!(
                "{WORKTREE_REDIRECTED}: {} was changed, so recovery left the worktree as it is",
                file.display()
            ),
            diagnostic_ref: None,
        }),
    )
    .await?;
    write(state, Body::RunStatus(set)).await
}

/// The `run.error` code of an interrupted Run whose worktree pointer files
/// were changed.
const WORKTREE_REDIRECTED: &str = "worktree_redirected";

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
                }
                Body::RunError(error) => {
                    if error.code == "known_limit" {
                        facts.limited.insert(error.run.to_string());
                    }
                }
                Body::BatchStep(step) => facts.steps.push(step),
                Body::SegmentOpen(_)
                | Body::MilestoneSealed(_)
                | Body::CriterionEvidence(_)
                | Body::TaskStatus(_)
                | Body::RunStatus(_)
                | Body::ImportAlias(_)
                | Body::LegacyEntity(_)
                | Body::LegacyDecision(_)
                | Body::LegacyRef(_)
                | Body::MemoryNote(_)
                | Body::EntityCreated(_)
                | Body::EntityEdited(_)
                | Body::EntityStatus(_)
                | Body::PlanSubmitted(_)
                | Body::RecordAppended(_)
                | Body::EvidenceRecorded(_)
                | Body::RunLaunch(_)
                | Body::RunPhase(_)
                | Body::LoginPaused(_)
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
#[derive(Debug)]
enum Unsaved {
    /// A pointer file of the worktree, its HEAD among them, no longer
    /// names the Task's own git directory or branch, so no git ran on the
    /// worktree.
    Redirected(PathBuf),
    /// The worktree could not be read, a git call failed or the patch
    /// could not be written.
    Failed(String),
}

/// Saves the uncommitted work of the worktree at `path` of `run`, a Run of
/// `task`, its untracked files included, as one patch file `patch`, then
/// resets the worktree and its Task branch to `target`, the Task's last
/// committed step, or to the point where the Task branch left the branch
/// the main checkout `main` has checked out when the Task has none.
///
/// The worktree's pointer files are checked first, and its HEAD must name
/// the Task branch. The reset moves the Task branch by its full name and
/// rewrites the index and the files with `read-tree`, which moves no ref,
/// so no other branch can move whatever the worktree's HEAD says.
///
/// The patch names the untracked files first, then holds the diff against
/// the Task branch with every untracked file as a new file, so `git apply`
/// restores the whole work.
///
/// # Errors
///
/// Returns [`Unsaved::Redirected`] naming the changed pointer file before
/// any git call on the worktree, and [`Unsaved::Failed`] with git's message
/// when a call fails, as for a Task branch that moved meanwhile, or the
/// file system's when the patch cannot be written; the worktree is reset
/// only after the patch is written.
fn save_and_reset(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    target: Option<&ObjectId>,
    run: &RunKey,
    patch: &Path,
) -> Result<(), Unsaved> {
    let tree = match eawf_git::worktree::ensure(main, path, task) {
        Ok(tree) => tree,
        Err(WorktreeError::Redirected { file }) => return Err(Unsaved::Redirected(file)),
        Err(error) => return Err(Unsaved::Failed(error.to_string())),
    };
    save_and_reset_branch(main, &tree, target, run, patch).map_err(Unsaved::Failed)
}

/// Saves and resets the verified Task worktree `tree`, as
/// [`save_and_reset`] says.
///
/// # Errors
///
/// As [`save_and_reset`]'s [`Unsaved::Failed`].
fn save_and_reset_branch(
    main: &Path,
    tree: &TaskWorktree,
    target: Option<&ObjectId>,
    run: &RunKey,
    patch: &Path,
) -> Result<(), String> {
    let branch = format!("refs/heads/{}", tree.branch);
    let current = text(&git(
        &tree.path,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )?);
    let tree = tree.path.as_path();
    let untracked = git(tree, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let untracked: Vec<String> = untracked
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    if !untracked.is_empty() {
        git(tree, &["add", "--intent-to-add", "--all"])?;
    }
    let diff = git(tree, &["diff", "--binary", &current])?;
    let target = match target {
        Some(target) => target.as_str().to_owned(),
        None => {
            let head = text(&git(main, &["rev-parse", "--verify", "HEAD"])?);
            text(&git(tree, &["merge-base", &current, &head])?)
        }
    };
    let mut saved = format!(
        "The uncommitted work of {run}, saved before its worktree was reset to {target}.\n"
    );
    if !untracked.is_empty() {
        saved.push_str("Untracked files, below as new files:\n");
        for name in &untracked {
            saved.push_str(&format!("  {name}\n"));
        }
    }
    saved.push('\n');
    let mut bytes = saved.into_bytes();
    bytes.extend_from_slice(&diff);
    fs::write(patch, bytes)
        .map_err(|error| format!("cannot write {}: {error}", patch.display()))?;
    git(
        tree,
        &["update-ref", "--no-deref", &branch, &target, &current],
    )?;
    git(tree, &["read-tree", "--reset", "-u", &target]).map(drop)
}

/// Runs `git -C <dir> <args>` with the repository's file system monitor
/// and hook folder off, and returns its standard output.
///
/// # Errors
///
/// Returns git's message when it cannot start or exits other than 0.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>, String> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(eawf_git::commit::without_repository_programs(args))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let command: Vec<_> = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect();
    Err(format!(
        "git {} failed: {}",
        command.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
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

    use super::{at_boot, recover};
    use crate::journal::{self, Continuation};
    use crate::ops::Call;
    use crate::repo_state::RepoState;
    use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, TASK, TestResult, scenario};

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
        static FIXTURES: AtomicU32 = AtomicU32::new(0);
        let instance = Instance::parse(&format!(
            "t{}-{}",
            std::process::id(),
            FIXTURES.fetch_add(1, Ordering::Relaxed)
        ))?;
        Fixture::with(scenario(name)?, SUBSCRIPTION, |workers| {
            workers.instance = instance;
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

    fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        Ok(super::text(&super::git(dir, args)?))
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
            let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, move |workers| {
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
    async fn an_interrupted_run_is_decided_after_the_jail_check() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use eawf_jail::windows::probe::WorkFolder;

        let probes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        let present = std::env::current_exe()?;
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, move |workers| {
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
        let run = launched(&state, "RUN-00000001", TASK).await?;
        session(&state, &run).await?;
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        assert_eq!(probes.load(Ordering::SeqCst), 1);
        // The program in place of bwrap is none: the Run started and failed.
        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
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
        for step in [
            BatchStepDone::Dispatched(DispatchedRef {
                provider_session: SESSION.to_owned(),
            }),
            BatchStepDone::Reported(ReportedRef {
                verdict: Verdict::Pass,
            }),
            BatchStepDone::Committed(CommittedRef {
                sha: ObjectId::try_from(sha)?,
                tree: ObjectId::try_from(tree)?,
            }),
        ] {
            journal::append(
                &state,
                batch.clone(),
                Some(task.clone()),
                Some(run.clone()),
                step,
            )
            .await?;
        }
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
        journal::append(
            &state,
            "BAT-0001".parse()?,
            Some(TASK.parse()?),
            Some(run.clone()),
            BatchStepDone::Committed(CommittedRef {
                sha: ObjectId::try_from(sha)?,
                tree: ObjectId::try_from(committed_tree)?,
            }),
        )
        .await?;
        let main_branch = git(&fixture.main, &["symbolic-ref", "HEAD"])?;
        let before = git(&fixture.main, &["rev-parse", &main_branch])?;
        let head = tree.git_dir.join("HEAD");
        fs::write(&head, format!("ref: {main_branch}\n"))?;
        fs::write(tree.path.join("unsaved.txt"), "unsaved\n")?;
        kill(&fixture, state).await?;

        let state = self::state(&fixture).await?;
        let recovered = recover(&fixture.hub, &state).await?;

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
        let scope = eawf_jail::scope_unit(&fixture.hub.workers.instance, &run, 1);
        let mut survivor = Survivor {
            child: eawf_layout::process::command(eawf_jail::linux::SYSTEMD_RUN)
                .args(["--user", "--scope", "--quiet"])
                .arg(format!("--unit={scope}"))
                .args(["/usr/bin/sleep", "300"])
                .stdin(std::process::Stdio::null())
                .spawn()?,
            scope: scope.clone(),
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !scope_active(&scope)? {
            if let Some(status) = survivor.child.try_wait()? {
                return Err(format!("the scope {scope} did not start: {status}").into());
            }
            if std::time::Instant::now() > deadline {
                return Err(format!("the scope {scope} did not start").into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        kill(&fixture, state).await?;

        at_boot(&fixture.hub).await;

        let exited = survivor.child.try_wait()?;
        assert!(exited.is_some(), "the scope's process outlived recovery");
        assert!(!scope_active(&scope)?, "the scope {scope} is still loaded");
        fixture.ended(run.as_str()).await?;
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
            .hub
            .workers
            .runs
            .join(run.as_str())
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

    /// Whether the user scope `scope` is active.
    fn scope_active(scope: &str) -> Result<bool, Box<dyn Error>> {
        let output = eawf_layout::process::command("systemctl")
            .args(["--user", "is-active", &format!("{scope}.scope")])
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(output.status.success())
    }
}
