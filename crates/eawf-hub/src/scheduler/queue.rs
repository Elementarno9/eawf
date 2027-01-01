//! The queue of Runs waiting for admission, each with its wait cause.
//!
//! A dispatch hands its QUEUED Run to [`Scheduler::submit`], which starts
//! its supervisor at once when admission lets it, and keeps it otherwise.
//! While any Run waits, one retry task asks admission again every 30 s and
//! as soon as a Run ends. A Run that has waited 10 minutes while no worker
//! Run was live files one `admission_waiting` notice, cleared when it
//! starts. The retry Run of an infrastructure ending goes through the queue
//! too, so it waits, is cancelled and is listed as any other. A cancel ends
//! a waiting Run where it waits; a drain drops the waiting Runs, which stay
//! as they are in the store for the next start to queue again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::merge;
use eawf_layout::RuntimeKind;
use eawf_model::error::ErrorCode;
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::run::RunExitClass;
use eawf_model::runtime_ops::{AdmissionReading, AdmissionWait, QueuedRun};
use eawf_model::seal::UtcTimestamp;
use eawf_model::status::RunStatus;
use eawf_model::urn::{EntityKey, Urn, UrnError, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::log::{NewRecord, replay_runs};
use eawf_store::record::{
    Body, ErrorSide, Notice, Payload, Record, RequestStamp, RunError, RunStatusSet, Usage,
};
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::admission::{self, MemoryShort, RESERVE_MB, REVIEWER_SLOT_MB};
use super::audit;
use super::login::{self, Logins};
use crate::index::is_terminal;
use crate::notice::{self, Cause};
use crate::ops::dispatch::run_status;
use crate::ops::domain::refusal;
use crate::ops::stalls::Stalls;
use crate::registry::{self, Refusal};
use crate::repo_state::RepoState;
use crate::server::Hub;
use crate::worker::supervise::{self, Channels, HubRun, LiveEntry, Review, Start, hub_run};
use crate::worker::task_status::{self, RunMove};

/// How often a waiting Run is asked about again when no Run ends.
pub(super) const RETRY_EVERY: Duration = Duration::from_secs(30);

/// How long an admitted Run's estimate stays taken from the readings: a
/// reading does not see the memory of a Run whose process still grows.
const HOLD_ESTIMATE: Duration = Duration::from_secs(60);

/// How long a Run waits with no live worker Run before its notice.
pub(super) const NOTICE_AFTER: Duration = Duration::from_secs(10 * 60);

/// The bytes of one MB.
const MB: u64 = 1 << 20;

/// The actor of the notice records the queue writes.
const HUB_ACTOR: &str = "hub";

/// Reads the bytes of memory available to start a Run.
type MemoryReading = Box<dyn Fn() -> io::Result<u64> + Send + Sync>;

/// The Runs of the hub waiting for admission and the live ones, shared by
/// every repository.
pub struct Scheduler {
    memory: MemoryReading,
    inner: Mutex<Inner>,
    /// Woken by each Run's end.
    ended: Notify,
    /// The logins admission is paused on.
    pub(crate) logins: Logins,
    /// The stalls of the live Runs.
    pub(crate) stalls: Stalls,
}

#[derive(Default)]
struct Inner {
    /// The waiting Runs, oldest first.
    waiting: Vec<Waiting>,
    /// The admitted Runs whose supervisor has not returned.
    live: BTreeMap<HubRun, Live>,
    /// Whether the retry task runs.
    retrying: bool,
}

/// A QUEUED Run that admission has not let start.
struct Waiting {
    state: Arc<RepoState>,
    start: Start,
    channels: Channels,
    estimate_mb: u64,
    queued_at: UtcTimestamp,
    since: Instant,
    wait: AdmissionWait,
    noticed: bool,
}

/// An admitted Run.
struct Live {
    project: ProjectCode,
    state: Arc<RepoState>,
    run: RunKey,
    task: TaskKey,
    estimate_mb: u64,
    queued_at: UtcTimestamp,
    admitted: Instant,
    /// Whether it is a reviewer Run, which has the reviewer slot and takes
    /// nothing of the pool.
    reviewer: bool,
}

/// What one admission pass decided, acted on outside the lock.
#[derive(Default)]
struct Decided {
    started: Vec<Waiting>,
    notices: Vec<(Arc<RepoState>, RunKey, String)>,
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.lock();
        f.debug_struct("Scheduler")
            .field("waiting", &inner.waiting.len())
            .field("live", &inner.live.len())
            .field("retrying", &inner.retrying)
            .finish_non_exhaustive()
    }
}

impl Scheduler {
    /// A scheduler with no Run that reads the available memory with
    /// `memory`, which returns bytes; the hub passes
    /// [`eawf_platform::memory::available_bytes`].
    pub fn new(memory: impl Fn() -> io::Result<u64> + Send + Sync + 'static) -> Self {
        Self {
            memory: Box::new(memory),
            inner: Mutex::new(Inner::default()),
            ended: Notify::new(),
            logins: Logins::default(),
            stalls: Stalls::default(),
        }
    }

    /// Queues the QUEUED Run `start` describes, of the repository `state`,
    /// with the `channels` [`supervise::Workers::register`] gave it, and
    /// starts its supervisor when admission lets it now.
    ///
    /// # Errors
    ///
    /// Refuses with `run_admission_refused`, naming the reading and the
    /// Run's estimate, when the memory is short; the Run stays queued and
    /// starts once a later check admits it. Refuses with
    /// `run_admission_refused`, naming the in-flight tokens and
    /// `budget.inflight_tokens`, while the budget interlock holds admission;
    /// the Run stays queued too. Answers
    /// [`Refusal::Internal`] when the clock cannot be read; nothing is
    /// queued then. Refuses nothing while the hub drains, which leaves the
    /// Run for the next start.
    pub(crate) async fn submit(
        &self,
        hub: &Arc<Hub>,
        state: Arc<RepoState>,
        start: Start,
        channels: Channels,
    ) -> Result<(), Refusal> {
        let run = start.run.clone();
        let activity = start.activity;
        let estimate_mb = admission::estimate_mb(activity);
        let repo = Arc::clone(&state);
        // What the queue shows until the first pass decides the Run.
        let wait = if takes_the_slot(&start) {
            AdmissionWait::ReviewerSlot
        } else {
            AdmissionWait::MaxRuns
        };
        let queued = Waiting {
            state,
            start,
            channels,
            estimate_mb,
            queued_at: registry::now()?,
            since: Instant::now(),
            wait,
            noticed: false,
        };
        self.lock().waiting.push(queued);
        let reading = self.admit(hub).await;
        let (wait, taken_mb) = {
            let inner = self.lock();
            let wait = inner
                .waiting
                .iter()
                .find(|waiting| {
                    waiting.state.project() == repo.project() && waiting.start.run == run
                })
                .map(|waiting| waiting.wait);
            (wait, taken_mb(&inner))
        };
        match (wait, reading) {
            (Some(AdmissionWait::Memory), Some(reading)) => Err(refusal(
                ErrorCode::RunAdmissionRefused,
                run.as_str(),
                MemoryShort {
                    available_mb: reading.available_mb,
                    taken_mb,
                    estimate_mb,
                    activity,
                }
                .to_string(),
                "the Run stays queued and starts once enough memory is free; free memory, or cancel the Run",
            )),
            (Some(AdmissionWait::BudgetInterlock), Some(_)) => {
                Err(crate::budget::refuse(hub, &repo, &run).await)
            }
            _ => Ok(()),
        }
    }

    /// Returns the reading admission decides on now, with
    /// `hub.max_runs` read from the user file `user_config`.
    ///
    /// # Errors
    ///
    /// Returns the message of a user file that cannot be read or loaded,
    /// or whose `hub.max_runs` does not have its type.
    pub(crate) fn reading(&self, user_config: &Path) -> Result<AdmissionReading, String> {
        let max_runs = user_setting::<u32>(user_config, "hub.max_runs")?;
        let available_mb = match (self.memory)() {
            Ok(bytes) => Some(bytes / MB),
            Err(error) => {
                tracing::warn!(%error, "the available memory cannot be read");
                None
            }
        };
        Ok(AdmissionReading {
            max_runs,
            live_runs: live_count(&self.lock()),
            available_mb,
            reserve_mb: RESERVE_MB,
            reviewer_slot_mb: REVIEWER_SLOT_MB,
        })
    }

    /// Returns the waiting and live worker Runs of the repository
    /// `project`, in key order: as Run keys grow with each dispatch, the
    /// waiting ones are in their queue order.
    pub(crate) fn runs_of(&self, project: &ProjectCode) -> Vec<QueuedRun> {
        let inner = self.lock();
        let waiting = inner
            .waiting
            .iter()
            .filter(|waiting| waiting.state.project() == project)
            .map(|waiting| QueuedRun {
                run: waiting.start.run.clone(),
                task: Some(waiting.start.task.clone()),
                status: RunStatus::Queued,
                waiting: Some(waiting.wait),
                estimate_mb: waiting.estimate_mb,
                queued_at: waiting.queued_at.clone(),
            });
        let live = inner
            .live
            .values()
            .filter(|live| live.project == *project)
            .map(|live| QueuedRun {
                run: live.run.clone(),
                task: Some(live.task.clone()),
                status: RunStatus::Running,
                waiting: None,
                estimate_mb: live.estimate_mb,
                queued_at: live.queued_at.clone(),
            });
        let mut runs: Vec<QueuedRun> = waiting.chain(live).collect();
        runs.sort_by(|a, b| a.run.as_str().cmp(b.run.as_str()));
        runs
    }

    /// Returns each live worker Run with its repository, in key order.
    pub(crate) fn live(&self) -> Vec<(Arc<RepoState>, RunKey)> {
        self.lock()
            .live
            .values()
            .map(|live| (Arc::clone(&live.state), live.run.clone()))
            .collect()
    }

    /// Returns the tokens the live worker Runs have spent, each Run's
    /// usage readings summed over its lanes, and the number of live Runs.
    ///
    /// # Errors
    ///
    /// Returns the store's refusal of a `run` stream that cannot be read,
    /// and [`StoreError::WriterStopped`] when the read panicked.
    pub(crate) async fn inflight(&self) -> Result<(u64, u32), StoreError> {
        let (repos, count) = {
            let inner = self.lock();
            let mut repos: BTreeMap<String, (Arc<RepoState>, BTreeSet<String>)> = BTreeMap::new();
            for live in inner.live.values() {
                repos
                    .entry(live.project.to_string())
                    .or_insert_with(|| (Arc::clone(&live.state), BTreeSet::new()))
                    .1
                    .insert(live.run.to_string());
            }
            (repos, live_count(&inner))
        };
        let mut tokens = 0_u64;
        for (state, runs) in repos.into_values() {
            let log_dir =
                state
                    .repo()
                    .runtime(RuntimeKind::Log)
                    .map_err(|error| StoreError::Io {
                        path: state.repo().main_root.clone(),
                        reason: error.to_string(),
                    })?;
            let spent = tokio::task::spawn_blocking(move || {
                let mut records = Vec::new();
                replay_runs(&log_dir, |record| records.push(record))
                    .map(|()| tally(&records, &runs))
            })
            .await
            .map_err(|_| StoreError::WriterStopped)??;
            tokens = tokens.saturating_add(spent);
        }
        Ok((tokens, count))
    }

    /// Runs one admission pass over the waiting Runs, oldest first, files
    /// the notices it decided and starts the Runs it admitted; keeps the
    /// retry task running while any Run waits.
    ///
    /// Returns the reading the pass decided on; `None` when the user file
    /// could not be read or the hub drains, so no Run was decided.
    pub(super) async fn admit(&self, hub: &Arc<Hub>) -> Option<AdmissionReading> {
        self.end_cancelled(hub).await;
        if hub.repos.is_draining() {
            // The drain waits for the repository each waiting Run holds.
            let waiting = std::mem::take(&mut self.lock().waiting);
            for waiting in &waiting {
                tracing::info!(
                    run = waiting.start.run.as_str(),
                    "the hub drains: the Run waits for the next start"
                );
            }
            return None;
        }
        let mut reading = match self.reading(&hub.workers.user_config) {
            Ok(reading) => reading,
            Err(error) => {
                tracing::warn!(%error, "admission is skipped: the user settings cannot be read");
                self.keep_retrying(hub);
                return None;
            }
        };
        self.reroute(hub).await;
        let held = crate::budget::holds(hub).await;
        let decided = self.decide(hub, &mut reading, held);
        for (state, run, text) in decided.notices {
            let filed = match run_urn(state.project(), &run) {
                Ok(subject) => notice::file(&state, Cause::AdmissionWaiting, Some(subject), text)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = filed {
                tracing::error!(run = run.as_str(), %error, "the admission_waiting notice was not filed");
            }
        }
        for waiting in decided.started {
            launch(hub, waiting);
        }
        self.keep_retrying(hub);
        Some(reading)
    }

    /// Ends each waiting Run a cancel was sent to: takes it from the queue,
    /// so nothing starts it, removes the Run home an interrupted Run kept
    /// and writes its one CANCELLED record, which answers the cancel. A Run
    /// whose record is not written goes back to the queue with its cancel,
    /// for the next pass.
    pub(crate) async fn end_cancelled(&self, hub: &Arc<Hub>) {
        let cancelled: Vec<Waiting> = self
            .lock()
            .waiting
            .extract_if(.., |waiting| waiting.channels.controls.is_cancelled())
            .collect();
        for mut waiting in cancelled {
            let Some(stamp) = waiting.channels.controls.take_cancel() else {
                continue;
            };
            let run = waiting.start.run.clone();
            hub.workers
                .remove_run_home(waiting.state.project(), &run)
                .await;
            let written = {
                let alone = waiting.state.mutating().await;
                cancel_unstarted(&waiting.state, &alone, &run, Some(&stamp)).await
            };
            match written {
                Ok(status) => {
                    waiting.channels.status.send_replace(status);
                    clear(&waiting.state, &run, "was cancelled").await;
                }
                Err(error) => {
                    tracing::error!(run = run.as_str(), %error, "the waiting Run was not cancelled");
                    waiting.channels.controls.hold_cancel(stamp);
                    self.lock().waiting.push(waiting);
                    self.keep_retrying(hub);
                }
            }
        }
    }

    /// Decides each waiting Run on `reading` under the lock, moving each
    /// admitted Run to the live ones and counting it into `reading`; while
    /// `held`, the budget interlock holds every one. Decides nothing once
    /// `hub` drains, which may begin after the pass did: the retry task then
    /// drops the waiting Runs.
    fn decide(&self, hub: &Hub, reading: &mut AdmissionReading, held: bool) -> Decided {
        let mut inner = self.lock();
        if hub.repos.is_draining() {
            return Decided::default();
        }
        let none_live = inner.live.is_empty();
        reading.live_runs = live_count(&inner);
        let mut slot_taken = inner.live.values().any(|live| live.reviewer);
        let mut taken_mb = taken_mb(&inner);
        let mut decided = Decided::default();
        for mut waiting in std::mem::take(&mut inner.waiting) {
            if waiting.channels.controls.is_cancelled() {
                inner.waiting.push(waiting);
                continue;
            }
            let paused = self
                .logins
                .paused(waiting.start.route.provider, waiting.start.auth);
            let reviewer = takes_the_slot(&waiting.start);
            let admitted = if paused {
                Err(AdmissionWait::LoginPaused)
            } else if reviewer {
                admission::decide_reviewer(held, slot_taken)
            } else {
                admission::decide(reading, held, taken_mb, waiting.estimate_mb)
            };
            match admitted {
                Ok(()) => {
                    if reviewer {
                        slot_taken = true;
                    } else {
                        taken_mb = taken_mb.saturating_add(waiting.estimate_mb);
                        reading.live_runs += 1;
                    }
                    inner.live.insert(
                        hub_run(waiting.state.project(), &waiting.start.run),
                        Live {
                            project: waiting.state.project().clone(),
                            state: Arc::clone(&waiting.state),
                            run: waiting.start.run.clone(),
                            task: waiting.start.task.clone(),
                            estimate_mb: waiting.estimate_mb,
                            queued_at: waiting.queued_at.clone(),
                            admitted: Instant::now(),
                            reviewer,
                        },
                    );
                    decided.started.push(waiting);
                }
                Err(wait) => {
                    waiting.wait = wait;
                    if !waiting.noticed && none_live && waiting.since.elapsed() >= NOTICE_AFTER {
                        waiting.noticed = true;
                        decided.notices.push((
                            Arc::clone(&waiting.state),
                            waiting.start.run.clone(),
                            waiting_text(&waiting, reading),
                        ));
                    }
                    inner.waiting.push(waiting);
                }
            }
        }
        decided
    }

    /// Reroutes each waiting Run on a paused login, then files the pause
    /// notices whose counts changed. A reviewer Run keeps its route, as a
    /// reroute picks one for the work of a Task.
    async fn reroute(&self, hub: &Hub) {
        let filings = {
            let mut inner = self.lock();
            let waiting = inner
                .waiting
                .iter_mut()
                .filter(|waiting| waiting.start.review.is_none())
                .map(|waiting| (&waiting.state, &mut waiting.start));
            self.logins.reroute(hub, waiting)
        };
        login::file(filings).await;
    }

    /// Starts the retry task when a Run waits and none runs.
    fn keep_retrying(&self, hub: &Arc<Hub>) {
        let mut inner = self.lock();
        if !inner.waiting.is_empty() && !inner.retrying {
            inner.retrying = true;
            tokio::spawn(retry(Arc::clone(hub)));
        }
    }

    /// Drops the ended Run `run` of the repository `project` from the live
    /// ones and wakes the retry task; one that is gone needs nothing.
    pub(crate) fn end(&self, project: &ProjectCode, run: &RunKey) {
        self.lock().live.remove(&hub_run(project, run));
        self.ended.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Asks admission again every [`RETRY_EVERY`], at each Run's end and when
/// the hub's drain begins, until no Run waits.
async fn retry(hub: Arc<Hub>) {
    let scheduler = &hub.scheduler;
    let mut logins = scheduler.logins.subscribe();
    loop {
        tokio::select! {
            () = tokio::time::sleep(RETRY_EVERY) => {}
            () = scheduler.ended.notified() => {}
            _ = logins.changed() => {}
            () = hub.repos.draining() => {}
        }
        scheduler.admit(&hub).await;
        let mut inner = scheduler.lock();
        if inner.waiting.is_empty() {
            inner.retrying = false;
            return;
        }
    }
}

/// The hold of one admitted Run on its slot, which its drop gives back with
/// the watch on its usage, however its supervisor ends. Its entry among the
/// live Runs goes last: who sees no live Run finds none in a slot either.
struct Admitted {
    hub: Arc<Hub>,
    project: ProjectCode,
    run: RunKey,
    watch: JoinHandle<()>,
    /// Dropped after [`Admitted::drop`] ran.
    _live: LiveEntry,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.watch.abort();
        self.hub.scheduler.end(&self.project, &self.run);
    }
}

/// Whether the Run `start` takes the reviewer slot and nothing of the pool, as
/// the review of one call does. An auditor works as long as any other Run.
fn takes_the_slot(start: &Start) -> bool {
    start
        .review
        .as_ref()
        .is_some_and(|review| !review.is_audit())
}

/// Starts the supervisor of the admitted Run `waiting` on its own task,
/// after clearing its notice, ends its live entry once it returns and
/// queues the retry Run it returns. A Run whose Task no longer waits for it,
/// or an auditor whose Batch does not, is ended in place of that. A supervisor that panics lets go of the
/// Run's worker, proxy and repository, and its Run ends FAILED.
fn launch(hub: &Arc<Hub>, waiting: Waiting) {
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        let Waiting {
            state,
            start,
            channels:
                Channels {
                    mut controls,
                    status,
                    entry,
                },
            ..
        } = waiting;
        let run = start.run.clone();
        let admitted = Admitted {
            watch: crate::budget::watch(&hub, &state, run.clone()),
            hub: Arc::clone(&hub),
            project: state.project().clone(),
            run: run.clone(),
            _live: entry,
        };
        // The Task an auditor is bound to has landed, so its Batch counts.
        let audits = start.review.as_ref().is_some_and(Review::is_audit);
        let awaited = if audits {
            audit::in_work(&state, &start.task).await
        } else {
            crate::recovery::in_work(&state, &start.task).await
        };
        match awaited {
            Ok(true) => {}
            Ok(false) => {
                hub.scheduler.end(state.project(), &run);
                let stamp = controls.take_cancel();
                let (code, message) = if audits {
                    audit::moved_on()
                } else {
                    moved_on(&start.task)
                };
                match end_unstarted(&hub, &state, &run, code, message, stamp.as_ref()).await {
                    Ok(ended) => {
                        status.send_replace(ended);
                    }
                    Err(error) => {
                        tracing::error!(run = run.as_str(), %error, "the Run was not ended");
                    }
                }
                return;
            }
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the Run waits for the next start: the status of its Task was not read");
                return;
            }
        }
        clear(&state, &run, "started").await;
        let supervised = {
            let (hub, state) = (Arc::clone(&hub), Arc::clone(&state));
            // Kept past a panic, so a cancel that waits hears the Run's end.
            let status = status.clone();
            tokio::spawn(async move {
                supervise::supervise(&hub, &state, start, controls, &status).await
            })
        }
        .await;
        let retry = match supervised {
            Ok(retry) => retry,
            Err(error) => {
                tracing::error!(run = run.as_str(), %error, "the Run's supervisor failed");
                hub.workers.remove_run_home(state.project(), &run).await;
                hub.scheduler.end(state.project(), &run);
                match fail_unsupervised(&state, &run).await {
                    Ok(ended) => {
                        status.send_replace(ended);
                    }
                    Err(error) => {
                        tracing::error!(run = run.as_str(), %error, "the Run was not ended");
                    }
                }
                None
            }
        };
        drop(admitted);
        if let Some((start, channels)) = retry {
            let run = start.run.clone();
            if let Err(refusal) = hub.scheduler.submit(&hub, state, start, channels).await {
                tracing::info!(
                    run = run.as_str(),
                    ?refusal,
                    "the retry Run waits for admission"
                );
            }
        }
    });
}

/// The `run.error` code of a Run that did not start as its Task no longer
/// waited for it.
const TASK_MOVED_ON: &str = "task_moved_on";

/// Why a Run of `task`, which no longer waits for its work, does not start:
/// the code and the message of its `run.error`.
pub(crate) fn moved_on(task: &TaskKey) -> (&'static str, String) {
    let message = format!(
        "{TASK_MOVED_ON}: {task} was put off, finished or given up while the Run waited, so the Run did not start"
    );
    (TASK_MOVED_ON, message)
}

/// Ends the Run `run` of `state`, which has no worker and does not start for
/// the reason `code` and `message` give: its Run home goes, then a
/// `run.error` with the reason and CANCELLED are written, unless the Run
/// ended before, and its notice is cleared. `stamp` is the cancel sent to it
/// meanwhile, if any, which the record answers.
///
/// Returns the status the Run has then.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or a record.
pub(crate) async fn end_unstarted(
    hub: &Hub,
    state: &RepoState,
    run: &RunKey,
    code: &str,
    message: String,
    stamp: Option<&RequestStamp>,
) -> Result<RunStatus, StoreError> {
    hub.workers.remove_run_home(state.project(), run).await;
    let status = {
        let alone = state.mutating().await;
        if let Some(ended) = ended(state, &alone, run).await? {
            return Ok(ended);
        }
        state
            .submit(NewRecord {
                actor: HUB_ACTOR.to_owned(),
                body: Body::RunError(RunError {
                    run: run.clone(),
                    code: code.to_owned(),
                    class: ErrorSide::Hub,
                    message,
                    diagnostic_ref: None,
                }),
            })?
            .await?;
        cancel_unstarted(state, &alone, run, stamp).await?
    };
    clear(state, run, "was cancelled").await;
    Ok(status)
}

/// The `run.error` code of a Run whose supervisor panicked.
const SUPERVISOR_FAILED: &str = "supervisor_failed";

/// Ends the Run `run` of `state`, whose supervisor panicked: a `run.error`
/// with code [`SUPERVISOR_FAILED`], then FAILED with no exit class, unless
/// the Run ended before. A defect of the hub is no infrastructure ending, so
/// the Run gets no retry that could fail the same way, and its Task fails
/// with it.
///
/// Returns the status the Run has then.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or a record.
async fn fail_unsupervised(state: &RepoState, run: &RunKey) -> Result<RunStatus, StoreError> {
    let alone = state.mutating().await;
    if let Some(ended) = ended(state, &alone, run).await? {
        return Ok(ended);
    }
    for body in [
        Body::RunError(RunError {
            run: run.clone(),
            code: SUPERVISOR_FAILED.to_owned(),
            class: ErrorSide::Hub,
            message: format!(
                "{SUPERVISOR_FAILED}: the hub's supervision of {run} stopped on a defect; the hub log holds its cause"
            ),
            diagnostic_ref: None,
        }),
        Body::RunStatus(RunStatusSet::moved(run.clone(), RunStatus::Failed, None)),
    ] {
        state
            .submit(NewRecord {
                actor: HUB_ACTOR.to_owned(),
                body,
            })?
            .await?;
    }
    task_status::follow(state, &alone, run, RunMove::Failed).await?;
    Ok(RunStatus::Failed)
}

/// The ending status of `run` of `state`, read under the repository's
/// mutation guard `alone`; `None` while it has none.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream.
pub(crate) async fn ended(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    run: &RunKey,
) -> Result<Option<RunStatus>, StoreError> {
    let runs = state.load_runs_locked(alone).await?;
    Ok(state
        .read(|index| run_status(index, run, runs))
        .filter(|status| is_terminal(*status)))
}

/// Ends the Run `run` of `state`, which has no worker, for the cancel
/// `stamp` or, without one, for the hub, under the repository's mutation
/// guard `alone`: CANCELLED with the request it answers, unless the Run
/// ended before. Its Task is PLANNED again.
///
/// Returns the status the Run has then.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or a record.
pub(crate) async fn cancel_unstarted(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    run: &RunKey,
    stamp: Option<&RequestStamp>,
) -> Result<RunStatus, StoreError> {
    if let Some(ended) = ended(state, alone, run).await? {
        return Ok(ended);
    }
    let mut set = RunStatusSet::moved(run.clone(), RunStatus::Cancelled, stamp.cloned());
    set.exit_class = Some(RunExitClass::Cancelled);
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::RunStatus(set),
        })?
        .await?;
    task_status::follow(state, alone, run, RunMove::Cancelled).await?;
    Ok(RunStatus::Cancelled)
}

/// Whether no process of the Run `run` of the repository `project` is left,
/// when its record says RUNNING and `workers` has no supervisor for it.
///
/// A supervisor removes the Run home once its worker is gone, so without
/// one there is no process. A Run home that stands is of a Run an earlier
/// hub left and this one could not recover, or could not be removed: what
/// [`crate::recovery::reap`] does not know to be gone may still use it. That
/// may take a while, so the caller holds no lock.
pub(crate) async fn is_worker_gone(
    workers: &supervise::Workers,
    project: &ProjectCode,
    run: &RunKey,
) -> bool {
    let home = tokio::fs::symlink_metadata(workers.run_home(project, run)).await;
    home.is_err_and(|error| error.kind() == ErrorKind::NotFound)
        || crate::recovery::reap(&workers.instance, project, run).await
}

/// Clears the `admission_waiting` notice of `run`, if one stands, which this
/// hub or the last one filed; `what` names the end of the wait, such as
/// `started`. A notice that cannot be cleared is logged.
pub(crate) async fn clear(state: &RepoState, run: &RunKey, what: &str) {
    let subject = run_urn(state.project(), run);
    let text = format!("{run} {what}");
    if let Err(error) = cleared(state, Cause::AdmissionWaiting, subject, text).await {
        tracing::error!(run = run.as_str(), %error, "the admission_waiting notice was not cleared");
    }
}

/// Clears the `retry_not_written` notice of `task`, if one stands, as the
/// new Run `run` works for it. A notice that cannot be cleared is logged.
pub(crate) async fn clear_missing_retry(state: &RepoState, task: &TaskKey, run: &RunKey) {
    let subject = task_urn(state.project(), task);
    let text = format!("{run} was created for {task}");
    if let Err(error) = cleared(state, Cause::RetryNotWritten, subject, text).await {
        tracing::error!(task = task.as_str(), %error, "the retry_not_written notice was not cleared");
    }
}

/// Clears the notice of `cause` about `subject` with `text`, if one stands.
///
/// # Errors
///
/// Returns why the URN does not form or the store refused the record.
pub(crate) async fn cleared(
    state: &RepoState,
    cause: Cause,
    subject: Result<Urn, UrnError>,
    text: String,
) -> Result<(), String> {
    let subject = subject.map_err(|error| error.to_string())?;
    let key = notice::key(cause, Some(&subject));
    let stands = state.read(|index| {
        index
            .runs_loaded()
            .is_some_and(|runs| index.notices(runs).contains_key(&key))
    });
    if !stands {
        return Ok(());
    }
    let cleared = Notice {
        key,
        code: cause.as_str().to_owned(),
        text,
        subject: Some(subject),
        cleared: true,
    };
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::Notice(cleared),
        })
        .map_err(|error| error.to_string())?
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

/// The text of the `admission_waiting` notice of `waiting`.
fn waiting_text(waiting: &Waiting, reading: &AdmissionReading) -> String {
    let available = reading
        .available_mb
        .map_or_else(|| "unknown".to_owned(), |mb| format!("{mb} MB"));
    format!(
        "{} has waited 10 minutes for admission ({:?}): available {available}, reserve {} MB, reviewer slot {} MB, estimate {} MB, {} of {} Runs live; free memory or lower hub.max_runs",
        waiting.start.run,
        waiting.wait,
        reading.reserve_mb,
        reading.reviewer_slot_mb,
        waiting.estimate_mb,
        reading.live_runs,
        reading.max_runs,
    )
}

/// The URN of `run` in the repository `project`, in its collapsed form.
pub(crate) fn run_urn(project: &ProjectCode, run: &RunKey) -> Result<Urn, UrnError> {
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Run(run.clone()),
    })
}

/// The URN of `task` in the repository `project`, in its collapsed form.
pub(crate) fn task_urn(project: &ProjectCode, task: &TaskKey) -> Result<Urn, UrnError> {
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Task(task.clone()),
    })
}

/// The number of live Runs in the pool, so without a reviewer Run;
/// `hub.max_runs` bounds it far below `u32`.
fn live_count(inner: &Inner) -> u32 {
    let pooled = inner.live.values().filter(|live| !live.reviewer);
    u32::try_from(pooled.count()).unwrap_or(u32::MAX)
}

/// The estimates of the live Runs in the pool admitted less than
/// [`HOLD_ESTIMATE`] ago, in MB.
fn taken_mb(inner: &Inner) -> u64 {
    inner
        .live
        .values()
        .filter(|live| !live.reviewer && live.admitted.elapsed() < HOLD_ESTIMATE)
        .fold(0, |sum, live| sum.saturating_add(live.estimate_mb))
}

/// Sums the tokens of the usage records in `records` of the Runs `runs`:
/// a cumulative reading replaces its lane's earlier ones, any other adds
/// to them.
fn tally(records: &[Record], runs: &BTreeSet<String>) -> u64 {
    let mut lanes: HashMap<(&str, &str), u64> = HashMap::new();
    for record in records {
        let Payload::Inline(Body::Usage(usage)) = &record.payload else {
            continue;
        };
        if !runs.contains(usage.run.as_str()) {
            continue;
        }
        let lane = lanes
            .entry((usage.run.as_str(), usage.lane.as_str()))
            .or_default();
        let spent = tokens(usage);
        *lane = if usage.is_cumulative {
            spent
        } else {
            lane.saturating_add(spent)
        };
    }
    lanes
        .values()
        .fold(0, |sum, spent| sum.saturating_add(*spent))
}

/// Every token one usage reading counts, of each kind.
fn tokens(usage: &Usage) -> u64 {
    [
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_5m_tokens,
        usage.cache_write_1h_tokens,
        usage.cache_write_unclassed_tokens,
        usage.reasoning_tokens,
    ]
    .into_iter()
    .fold(0, u64::saturating_add)
}

/// Reads the user-only setting `key` from the user file `user_config`,
/// an absent file counting as empty, so an unset key takes its built-in
/// value.
///
/// # Errors
///
/// Returns the message of a file that cannot be read or loaded, of a
/// value that does not have the type `T`, and of a key with no value.
pub(crate) fn user_setting<T: DeserializeOwned>(
    user_config: &Path,
    key: &str,
) -> Result<T, String> {
    let text = match std::fs::read_to_string(user_config) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(format!("cannot read {}: {error}", user_config.display())),
    };
    let inputs = LayerInputs {
        user: text.as_deref().map(|text| LayerText {
            file: "user config.toml",
            text,
        }),
        repository: None,
        local: None,
    };
    let layers = load::layers(&CATALOGUE, &inputs).map_err(|error| error.to_string())?;
    merge::resolve(&CATALOGUE, &layers, &BTreeMap::new())
        .settings
        .get(key)
        .and_then(|resolved| resolved.value.clone())
        .ok_or_else(|| format!("{key} is unset"))?
        .try_into()
        .map_err(|error| format!("{key} cannot be read: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;

    use eawf_store::record::{Body, Payload, Record, Usage, UsageQuality, UsageSource, UtcMillis};

    use super::{tally, user_setting};

    type TestResult = Result<(), Box<dyn Error>>;

    fn usage(
        run: &str,
        lane: &str,
        input: u64,
        cumulative: bool,
    ) -> Result<Record, Box<dyn Error>> {
        Ok(Record {
            seq: 0,
            prev: None,
            at: UtcMillis::try_from("2026-01-01T00:00:00.000Z".to_owned())?,
            actor: "hub".to_owned(),
            repo: "ABC".parse()?,
            payload: Payload::Inline(Body::Usage(Usage {
                run: run.parse()?,
                lane: lane.to_owned(),
                model: "claude-opus-5-5".to_owned(),
                input_tokens: input,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_write_5m_tokens: 0,
                cache_write_1h_tokens: 0,
                cache_write_unclassed_tokens: 0,
                reasoning_tokens: 0,
                usage_source: UsageSource::ProviderReceipt,
                is_cumulative: cumulative,
                quality: UsageQuality::Measured,
            })),
        })
    }

    #[test]
    fn tally_takes_the_last_cumulative_reading_and_adds_turn_readings() -> TestResult {
        let records = [
            usage("RUN-00000001", "0", 100, true)?,
            usage("RUN-00000001", "0", 300, true)?,
            usage("RUN-00000001", "1", 10, false)?,
            usage("RUN-00000001", "1", 20, false)?,
            usage("RUN-00000002", "0", 5000, true)?,
        ];
        let live: BTreeSet<String> = ["RUN-00000001".to_owned()].into();
        // 301 from lane 0's last cumulative reading, 11 + 21 from lane 1.
        assert_eq!(tally(&records, &live), 333);
        assert_eq!(tally(&records, &BTreeSet::new()), 0);
        assert_eq!(tally(&[], &live), 0);
        Ok(())
    }

    #[test]
    fn user_setting_reads_the_built_in_value_without_a_user_file() -> TestResult {
        let home = tempfile::tempdir()?;
        let file = home.path().join("config.toml");
        assert_eq!(user_setting::<u32>(&file, "hub.max_runs")?, 4);
        std::fs::write(&file, "schema_version = \"2.0\"\n[hub]\nmax_runs = 6\n")?;
        assert_eq!(user_setting::<u32>(&file, "hub.max_runs")?, 6);
        std::fs::write(
            &file,
            "schema_version = \"2.0\"\n[hub]\nmax_runs = \"six\"\n",
        )?;
        assert!(user_setting::<u32>(&file, "hub.max_runs").is_err());
        Ok(())
    }
}

/// The queue on hubs whose Runs launch the fake worker; the jail-off back
/// end runs on Linux only.
#[cfg(all(test, target_os = "linux"))]
mod run_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use eawf_config::model::Provider;
    use eawf_store::record::LoginAuth;
    use serde_json::Value;

    use super::testing::{
        Fixture, SUBSCRIPTION, TestResult, WAIT, fake_worker, runs_with, stop_clock, task,
    };
    use crate::scheduler::admission::{RESERVE_MB, REVIEWER_SLOT_MB};
    use crate::worker::supervise::tests::Log;
    use crate::worker::supervise::{Launcher, WorkerProgram};

    /// Memory no admission refuses, in MB.
    const PLENTY_MB: u64 = 1 << 30;

    /// Memory that admits no Run, in MB.
    const SHORT_MB: u64 = 1;

    /// Claude alone, so a Run waits on its paused login.
    const NO_FALLBACK: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n[routing]\nfallback = { on = [\"rate_limited\", \"unavailable\"], to = [\"claude\"] }\n";

    /// How long a drain may take that waits for no Run.
    const DRAIN: Duration = Duration::from_secs(5);

    /// Waits until the last status of `run` is `status`.
    async fn reaches(fixture: &Fixture, run: &str, status: &str) -> TestResult {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let last = statuses(fixture, run)?.pop();
            if last.as_ref().is_some_and(|last| last["status"] == status) {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline {
                return Err(format!("{run} is {last:?}, not {status}").into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The `run.status` records of `run`, in order.
    fn statuses(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        Ok(fixture
            .of("run.status")?
            .into_iter()
            .filter(|set| set["run"] == run)
            .collect())
    }

    /// The first Run that waits in the queue, once one does.
    async fn first_waiting(fixture: &Fixture) -> Result<String, Box<dyn std::error::Error>> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(run) = runs_with(&fixture.queue().await?, "QUEUED").pop() {
                return Ok(run);
            }
            if tokio::time::Instant::now() > deadline {
                return Err("no Run waits".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_a_queued_run_dequeues_it() -> TestResult {
        let fixture = Fixture::new("sleep", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let run = first_waiting(&fixture).await?;

        let answer = tokio::time::timeout(Duration::from_secs(2), fixture.cancel(&run)).await??;

        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        assert_eq!(answer["replayed"], false, "{answer}");
        let moves = statuses(&fixture, &run)?;
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(moves[0]["status"], "CANCELLED");
        assert_eq!(moves[0]["exit_class"], "cancelled");
        assert_eq!(
            moves[0]["request"]["idempotency_key"],
            format!("cancel-{run}")
        );
        assert_eq!(fixture.queue().await?["runs"], serde_json::json!([]));

        fixture.set_memory_mb(PLENTY_MB);
        fixture.hub.scheduler.admit(&fixture.hub).await;
        assert!(fixture.of("run.launch")?.is_empty());
        assert_eq!(statuses(&fixture, &run)?.len(), 1);
        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 0);

        let again = fixture.cancel(&run).await?;
        assert_eq!(again["status"], "CANCELLED", "{again}");
        assert_eq!(again["replayed"], true, "{again}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_lets_go_of_its_repository_when_a_drain_begins() -> TestResult {
        let mut fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let run = first_waiting(&fixture).await?;

        tokio::time::timeout(DRAIN, fixture.hub.repos.drain()).await?;
        assert!(statuses(&fixture, &run)?.is_empty(), "the Run stays QUEUED");
        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 0);

        fixture.restart().await?;
        assert_eq!(first_waiting(&fixture).await?, run);
        fixture.set_memory_mb(PLENTY_MB);
        fixture.hub.scheduler.admit(&fixture.hub).await;
        reaches(&fixture, &run, "COMPLETED").await?;
        assert_eq!(fixture.of("run.open")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_run_takes_the_place_of_a_second_dispatch() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let run = first_waiting(&fixture).await?;

        let second = fixture
            .call(
                "runtime.task.dispatch",
                serde_json::json!({"task": task(1), "idempotency_key": "second"}),
            )
            .await?;

        let error = &second["errors"][0];
        assert_eq!(error["code"], "child_scope_active", "{second}");
        assert_eq!(error["entity_ref"], run.as_str(), "{second}");
        assert_eq!(runs_with(&fixture.queue().await?, "QUEUED"), [run]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_run_of_a_task_that_moved_on_ends_with_its_reason() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let run = first_waiting(&fixture).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let moved = eawf_store::record::Body::TaskStatus(eawf_store::record::TaskStatusSet {
            task: task(1).parse()?,
            status: eawf_model::status::TaskStatus::Deferred,
            request: None,
        });
        state
            .submit(eawf_store::log::NewRecord {
                actor: "hub".to_owned(),
                body: moved,
            })?
            .await?;

        fixture.set_memory_mb(PLENTY_MB);
        fixture.hub.scheduler.admit(&fixture.hub).await;

        reaches(&fixture, &run, "CANCELLED").await?;
        let mut live = fixture.hub.workers.live_runs();
        tokio::time::timeout(WAIT, live.wait_for(|count| *count == 0)).await??;
        assert_eq!(statuses(&fixture, &run)?.len(), 1);
        assert!(fixture.of("run.open")?.is_empty());
        let errors = fixture.of("run.error")?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "task_moved_on", "{errors:?}");
        assert_eq!(fixture.queue().await?["runs"], serde_json::json!([]));
        Ok(())
    }

    /// Makes the waiting Run `run` of `fixture` the review of a call, or the
    /// auditor of a Batch when `audits`.
    fn reviews(
        fixture: &Fixture,
        run: &str,
        audits: bool,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<String>>, Box<dyn std::error::Error>> {
        let (summary, answer) = tokio::sync::oneshot::channel();
        let tree = audits.then(|| eawf_git::worktree::TaskWorktree {
            path: fixture.main.join("audit"),
            branch: "audit".to_owned(),
            git_dir: fixture.main.join(".git/worktrees/audit"),
        });
        let mut inner = fixture.hub.scheduler.lock();
        let waiting = inner
            .waiting
            .iter_mut()
            .find(|waiting| waiting.start.run.as_str() == run)
            .ok_or("the Run does not wait")?;
        waiting.start.review = Some(crate::worker::supervise::Review {
            of: run.parse()?,
            tree,
            greeted: std::sync::Arc::default(),
            waits: false,
            lost: std::sync::Arc::default(),
            summary,
        });
        Ok(answer)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_is_reviewed_while_an_auditor_is_live() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 2, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        fixture.dispatch(&task(2)).await?;
        let _audit = reviews(&fixture, "RUN-00000001", true)?;
        let _review = reviews(&fixture, "RUN-00000002", false)?;

        assert_eq!(started(&fixture)?, 2);

        let inner = fixture.hub.scheduler.lock();
        let slots: Vec<bool> = inner.live.values().map(|live| live.reviewer).collect();
        assert_eq!(slots, [false, true], "only the review takes the slot");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_auditor_waits_for_memory_as_any_run_of_the_pool() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let _audit = reviews(&fixture, "RUN-00000001", true)?;
        let scheduler = &fixture.hub.scheduler;
        let mut reading = scheduler.reading(&fixture.hub.workers.user_config)?;

        let decided = scheduler.decide(&fixture.hub, &mut reading, false);

        assert!(decided.started.is_empty());
        assert_eq!(
            scheduler.lock().waiting[0].wait,
            super::AdmissionWait::Memory
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_review_of_a_task_that_moved_on_does_not_start() -> TestResult {
        for (audits, code) in [(false, "task_moved_on"), (true, "audit_moved_on")] {
            let fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
            fixture.dispatch(&task(1)).await?;
            let run = first_waiting(&fixture).await?;
            // The Task is in no Batch, so no audit of it goes on.
            let answer = reviews(&fixture, &run, audits)?;
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let moved = eawf_store::record::TaskStatusSet {
                task: task(1).parse()?,
                status: eawf_model::status::TaskStatus::Deferred,
                request: None,
            };
            state
                .submit(eawf_store::log::NewRecord {
                    actor: "hub".to_owned(),
                    body: eawf_store::record::Body::TaskStatus(moved),
                })?
                .await?;

            fixture.set_memory_mb(PLENTY_MB);
            fixture.hub.scheduler.admit(&fixture.hub).await;

            reaches(&fixture, &run, "CANCELLED").await?;
            assert!(answer.await.is_err(), "{code}: it came to decide");
            assert!(fixture.of("run.open")?.is_empty(), "{code}");
            assert_eq!(fixture.of("run.error")?[0]["code"], code);
        }
        Ok(())
    }

    /// The provider an audit of work on Claude starts on, with both signed in,
    /// and whether it waits for that login, after the providers `lost` each lost
    /// an auditor to a rate limit.
    async fn audit_route(
        fixture: &Fixture,
        lost: &[Provider],
    ) -> Result<(Provider, bool), Box<dyn std::error::Error>> {
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let (summary, _answer) = tokio::sync::oneshot::channel();
        let review = crate::worker::supervise::Review {
            of: "RUN-00000001".parse()?,
            tree: Some(eawf_git::worktree::TaskWorktree {
                path: fixture.main.join("audit"),
                branch: "audit".to_owned(),
                git_dir: fixture.main.join(".git/worktrees/audit"),
            }),
            greeted: std::sync::Arc::default(),
            waits: false,
            lost: std::sync::Arc::default(),
            summary,
        };
        let shut: Vec<_> = lost
            .iter()
            .map(|provider| crate::ops::dispatch::Shut {
                provider: *provider,
                why: None,
            })
            .collect();
        let start = crate::ops::dispatch::start_audit(
            &fixture.hub,
            &state,
            "RUN-00000009".parse()?,
            (&"BAT-0001".parse()?, &task(1).parse()?),
            Some(Provider::Claude),
            &shut,
            review,
        )
        .await
        .map_err(|no_start| format!("{no_start:?}"))?;
        let waits = start.review.is_some_and(|review| review.waits);
        Ok((start.route.provider, waits))
    }

    /// For how long the Codex and the Claude login are limited, the providers
    /// that lost an auditor to a limit, and what [`audit_route`] gives then.
    type Limits<'a> = (
        Option<Duration>,
        Option<Duration>,
        &'a [Provider],
        (Provider, bool),
    );

    /// Checks the route of an audit under each of `cases` in one hub, where a
    /// pause only ever gets longer.
    async fn audit_routes(cases: &[Limits<'_>]) -> TestResult {
        let layer = format!("{SUBSCRIPTION}[accounts.codex]\nauth = \"subscription\"\n");
        let fixture = Fixture::with("report", &layer, 1, PLENTY_MB, |workers| {
            workers.certified = vec![Provider::Claude, Provider::Codex];
        })
        .await?;
        let login = fixture.hub.workers.operator_home.join(".codex");
        std::fs::create_dir_all(&login)?;
        std::fs::write(login.join("auth.json"), "{\"tokens\": {}}")?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let at = |wait: Duration| {
            let until = std::time::SystemTime::now() + wait;
            until
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_secs())
        };
        let logins = &fixture.hub.scheduler.logins;
        let auth = LoginAuth::Subscription;
        for (codex, claude, lost, expected) in cases {
            if let Some(wait) = codex {
                let limits = serde_json::json!({
                    "method": "account/rateLimits/updated",
                    "params": {"rateLimits": {
                        "rateLimitReachedType": "rate_limit_reached",
                        "primary": {"usedPercent": 100, "resetsAt": at(*wait)?},
                    }},
                });
                crate::scheduler::login::observe(logins, &state, Provider::Codex, auth, &limits)
                    .await;
            }
            if let Some(wait) = claude {
                let event = serde_json::json!({
                    "type": "rate_limit_event",
                    "rate_limit_info": {"status": "rejected", "resetsAt": at(*wait)?},
                });
                crate::scheduler::login::observe(logins, &state, Provider::Claude, auth, &event)
                    .await;
            }
            assert_eq!(logins.paused(Provider::Codex, auth), codex.is_some());
            assert_eq!(logins.paused(Provider::Claude, auth), claude.is_some());
            let route = audit_route(&fixture, lost).await?;
            let case = format!("codex {codex:?}, claude {claude:?}, lost {lost:?}");
            assert_eq!(route, *expected, "{case}");
        }
        Ok(())
    }

    const MINUTE: Option<Duration> = Some(Duration::from_secs(60));
    const HOUR: Option<Duration> = Some(Duration::from_secs(3600));
    const TWO_HOURS: Option<Duration> = Some(Duration::from_secs(7200));
    const LOST_BY_BOTH: [Provider; 2] = [Provider::Claude, Provider::Codex];

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_audit_leaves_a_login_that_is_limited_beyond_its_wait() -> TestResult {
        let on_codex = [Provider::Codex];
        audit_routes(&[
            (None, None, &[], (Provider::Codex, false)),
            // A lost Run sends the audit away whatever the pause is.
            (None, None, &on_codex, (Provider::Claude, false)),
            // Both lost one: the login that is free first, then the other.
            (None, None, &LOST_BY_BOTH, (Provider::Claude, true)),
            (MINUTE, None, &[], (Provider::Codex, false)),
            (MINUTE, None, &on_codex, (Provider::Claude, false)),
            (MINUTE, None, &LOST_BY_BOTH, (Provider::Claude, true)),
            (HOUR, None, &[], (Provider::Claude, false)),
            (HOUR, TWO_HOURS, &[], (Provider::Codex, true)),
        ])
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_audit_waits_for_the_login_that_is_free_first() -> TestResult {
        audit_routes(&[
            (None, MINUTE, &[Provider::Claude], (Provider::Codex, false)),
            (None, MINUTE, &LOST_BY_BOTH, (Provider::Codex, true)),
            (TWO_HOURS, HOUR, &[], (Provider::Claude, true)),
        ])
        .await
    }

    /// One admission decision over plenty of memory, with nothing between it
    /// and what the test did before.
    fn started(fixture: &Fixture) -> Result<usize, Box<dyn std::error::Error>> {
        fixture.set_memory_mb(PLENTY_MB);
        let scheduler = &fixture.hub.scheduler;
        let mut reading = scheduler.reading(&fixture.hub.workers.user_config)?;
        let decided = scheduler.decide(&fixture.hub, &mut reading, false);
        Ok(decided.started.len())
    }

    #[tokio::test]
    async fn a_waiting_run_whose_cancel_is_pending_does_not_start() -> TestResult {
        let fixture = Fixture::new("sleep", SUBSCRIPTION, 2, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        fixture.dispatch(&task(2)).await?;
        let stamp = eawf_store::record::RequestStamp::new(
            "runtime.run.control.request",
            "cancel",
            &serde_json::json!({}),
        )?;
        fixture
            .hub
            .workers
            .send(
                &"RUN-00000001".parse()?,
                &"ABC".parse()?,
                &stamp,
                eawf_model::runtime_ops::RunControl::Cancel,
            )
            .map_err(|not_sent| format!("{not_sent:?}"))?;

        assert_eq!(started(&fixture)?, 1);

        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "QUEUED"), ["RUN-00000001"], "{queue}");
        Ok(())
    }

    #[tokio::test]
    async fn no_run_starts_once_a_drain_began() -> TestResult {
        let fixture = Fixture::new("sleep", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let mut drain = std::pin::pin!(fixture.hub.repos.drain());
        // One poll begins the drain, which then waits for the queued Run, and
        // lets no other task see it yet.
        let done =
            std::future::poll_fn(|cx| std::task::Poll::Ready(drain.as_mut().poll(cx).is_ready()))
                .await;
        assert!(!done, "the drain did not wait");

        assert_eq!(started(&fixture)?, 0);

        fixture.hub.scheduler.admit(&fixture.hub).await;
        drain.await;
        assert!(fixture.of("run.open")?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_run_is_live_under_its_own_key() -> TestResult {
        // The first worker crashes and leaves a mark, by which its retry
        // sleeps.
        let marks = tempfile::tempdir()?;
        let launcher = Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                r#"if [ -e "$1" ]; then exec "$0" sleep; fi; : > "$1"; exec "$0" crash"#.into(),
                fake_worker()?.into_os_string(),
                marks.path().join("crashed").into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::with("sleep", SUBSCRIPTION, 1, PLENTY_MB, |workers| {
            workers.launcher = launcher;
        })
        .await?;
        fixture.dispatch(&task(1)).await?;
        let retry = "RUN-00000002";
        reaches(&fixture, retry, "RUNNING").await?;

        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "RUNNING"), [retry], "{queue}");
        assert_eq!(queue["runs"].as_array().map(Vec::len), Some(1), "{queue}");
        assert_eq!(queue["admission"]["live_runs"], 1, "{queue}");
        let last = statuses(&fixture, "RUN-00000001")?.pop();
        assert_eq!(last.ok_or("no status")?["status"], "FAILED");

        let cancelled = fixture.cancel(retry).await?;
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        // A Run whose ending is told holds no slot any more.
        assert_eq!(fixture.queue().await?["runs"], serde_json::json!([]));
        Ok(())
    }

    /// The test holds the queue, so a Run that ends cannot leave it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_run_is_live_and_has_no_ending_until_it_left_the_queue() -> TestResult {
        let marks = tempfile::tempdir()?;
        let go = marks.path().join("go");
        let launcher = Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                r#"while [ ! -e "$1" ]; do sleep 0.02; done; exec "$0" report"#.into(),
                fake_worker()?.into_os_string(),
                go.clone().into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::with("report", SUBSCRIPTION, 1, PLENTY_MB, |workers| {
            workers.launcher = launcher;
        })
        .await?;
        fixture.dispatch(&task(1)).await?;
        let run = "RUN-00000001";
        reaches(&fixture, run, "RUNNING").await?;
        let home = fixture.run_home(run);
        let deadline = std::time::Instant::now() + WAIT;
        while !home.exists() {
            assert!(std::time::Instant::now() < deadline, "no Run home came");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let mut live = fixture.hub.workers.live_runs();
        {
            let held = fixture.hub.scheduler.lock();
            std::fs::write(&go, "")?;
            while home.exists() {
                assert!(std::time::Instant::now() < deadline, "the Run home stays");
                std::thread::sleep(Duration::from_millis(5));
            }
            // Long enough for the writes that would follow.
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(*live.borrow_and_update(), 1);
            let last = statuses(&fixture, run)?.pop().ok_or("no status")?;
            assert_eq!(last["status"], "RUNNING", "{last}");
            drop(held);
        }

        tokio::time::timeout(WAIT, live.wait_for(|count| *count == 0)).await??;
        assert_eq!(fixture.queue().await?["runs"], serde_json::json!([]));
        reaches(&fixture, run, "COMPLETED").await
    }

    /// Memory that covers the estimate of one Task Run and no more, in MB.
    const ONE_RUN_MB: u64 = RESERVE_MB + REVIEWER_SLOT_MB + 4096;

    /// How long the estimate of an admitted Run counts, a number of the
    /// specification.
    const HOLD: Duration = Duration::from_secs(60);

    /// Dispatches two Tasks on a clock that stands still, where the memory
    /// covers one Run, and checks that the second waits on the first's
    /// estimate. The clock stands until the returned sender drops.
    async fn second_waits() -> Result<(Fixture, mpsc::Sender<()>), Box<dyn std::error::Error>> {
        let fixture = Fixture::new("sleep", SUBSCRIPTION, 2, ONE_RUN_MB).await?;
        let still = stop_clock();
        let first = fixture.dispatch(&task(1)).await?;
        assert_eq!(first["run"], "RUN-00000001", "{first}");

        let second = fixture.dispatch(&task(2)).await?;

        let error = &second["errors"][0];
        assert_eq!(error["code"], "run_admission_refused", "{second}");
        let message = error["message"].as_str().unwrap_or("");
        assert!(message.contains("just admitted Runs 4096 MB"), "{message}");
        waits_for_memory(&fixture).await?;
        Ok((fixture, still))
    }

    /// Checks that the second Run waits for memory while the first is live.
    async fn waits_for_memory(fixture: &Fixture) -> TestResult {
        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "RUNNING"), ["RUN-00000001"], "{queue}");
        assert_eq!(runs_with(&queue, "QUEUED"), ["RUN-00000002"], "{queue}");
        assert_eq!(queue["runs"][1]["waiting"], "memory", "{queue}");
        Ok(())
    }

    #[tokio::test]
    async fn admission_holds_estimates_across_passes() -> TestResult {
        let (fixture, _still) = second_waits().await?;

        let last = Duration::from_millis(1);
        tokio::time::advance(HOLD - last).await;
        fixture.hub.scheduler.admit(&fixture.hub).await;
        waits_for_memory(&fixture).await?;

        tokio::time::advance(last).await;
        fixture.hub.scheduler.admit(&fixture.hub).await;
        let queue = fixture.queue().await?;
        assert_eq!(
            runs_with(&queue, "RUNNING"),
            ["RUN-00000001", "RUN-00000002"],
            "{queue}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn admission_holds_no_estimate_of_an_ended_run() -> TestResult {
        let (fixture, still) = second_waits().await?;
        let waited = tokio::time::Instant::now();
        tokio::time::resume();
        drop(still);

        let cancelled = fixture.cancel("RUN-00000001").await?;

        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        reaches(&fixture, "RUN-00000002", "RUNNING").await?;
        assert!(waited.elapsed() < HOLD, "the estimate ran out");
        Ok(())
    }

    /// Drains a hub while the retry of the first Run, which plays
    /// `scenario`, waits on its paused login, and asserts that the retry
    /// waits on it again after the restart.
    async fn drains_during_a_pause(scenario: &str) -> TestResult {
        let mut fixture = Fixture::new(scenario, NO_FALLBACK, 1, PLENTY_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let deadline = tokio::time::Instant::now() + WAIT;
        while !fixture
            .hub
            .scheduler
            .logins
            .paused(Provider::Claude, LoginAuth::Subscription)
        {
            assert!(tokio::time::Instant::now() < deadline, "no pause came");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        reaches(&fixture, "RUN-00000001", "FAILED").await?;

        tokio::time::timeout(DRAIN, fixture.hub.repos.drain()).await?;
        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 0);

        fixture.restart().await?;
        let retry = first_waiting(&fixture).await?;
        assert_eq!(retry, "RUN-00000002");
        let queue = fixture.queue().await?;
        assert_eq!(queue["runs"][0]["waiting"], "login_paused", "{queue}");
        assert_eq!(fixture.of("run.launch")?.len(), 1);
        assert_eq!(fixture.of("login.paused")?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_in_a_rate_limit_pause_lets_go_of_its_repository_when_a_drain_begins()
    -> TestResult {
        drains_during_a_pause("rate_limit").await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_in_a_login_pause_lets_go_of_its_repository_when_a_drain_begins() -> TestResult {
        drains_during_a_pause("auth_failure").await
    }

    #[tokio::test]
    async fn a_retry_is_queued_after_the_run_it_retries_gave_its_memory_back() -> TestResult {
        let (log, _guard) = Log::start();
        // The memory covers one Run, so a retry queued while the first Run
        // is live would wait on its estimate.
        let fixture = Fixture::new("crash", SUBSCRIPTION, 1, ONE_RUN_MB).await?;
        fixture.dispatch(&task(1)).await?;

        reaches(&fixture, "RUN-00000002", "FAILED").await?;

        let log = log.text();
        assert!(!log.contains("the retry Run waits for admission"), "{log}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_queued_run_whose_origin_cannot_be_read_at_boot_stays_queued() -> TestResult {
        let mut fixture = Fixture::new("report", SUBSCRIPTION, 1, SHORT_MB).await?;
        fixture.dispatch(&task(1)).await?;
        let run = first_waiting(&fixture).await?;
        tokio::time::timeout(DRAIN, fixture.hub.repos.drain()).await?;
        let config = fixture.main.join(".git").join("config");
        let sound = std::fs::read_to_string(&config)?;
        std::fs::write(&config, format!("{sound}[remote \"origin\"]\n\turl\n"))?;
        fixture.set_memory_mb(PLENTY_MB);

        fixture.restart().await?;

        assert_eq!(fixture.queue().await?["runs"], serde_json::json!([]));
        assert!(statuses(&fixture, &run)?.is_empty(), "the Run stays QUEUED");
        assert!(fixture.of("run.launch")?.is_empty());

        tokio::time::timeout(DRAIN, fixture.hub.repos.drain()).await?;
        std::fs::write(&config, sound)?;
        fixture.restart().await?;
        reaches(&fixture, &run, "COMPLETED").await?;
        Ok(())
    }
}

/// The cancel of a Run whose record says RUNNING while no supervisor of this
/// hub has it.
#[cfg(test)]
mod cancel_tests {
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;

    use eawf_model::keys::RunKey;
    use eawf_model::run::{RunBinding, RunExitClass, RunRecord};
    use eawf_model::status::RunStatus;
    use eawf_store::log::NewRecord;
    use eawf_store::record::{Body, EntityCreated, EntityRow, RequestStamp, RunStatusSet};
    use serde_json::{Value, json};

    use super::testing::{Fixture, SUBSCRIPTION, TestResult, WAIT, task};
    use crate::repo_state::RepoState;

    /// Memory no admission refuses, in MB.
    const PLENTY_MB: u64 = 1 << 30;

    /// The Run each test cancels.
    const RUN: &str = "RUN-00000001";

    /// How long a cancel that must not answer yet is watched. One that
    /// answers too early fails the test; no other step waits on it.
    const NO_ANSWER: Duration = Duration::from_millis(500);

    async fn write(state: &RepoState, body: Body) -> TestResult {
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body,
            })?
            .await?;
        Ok(())
    }

    /// A hub over one Task and the state of its repository, which holds the
    /// Run [`RUN`] of the Task with a last status of RUNNING.
    async fn running() -> Result<(Fixture, Arc<RepoState>, RunKey), Box<dyn Error>> {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, PLENTY_MB).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = RUN.parse()?;
        let created = EntityCreated {
            request: RequestStamp::new("runtime.task.dispatch", RUN, &json!({}))?,
            entity: EntityRow::Run(RunRecord {
                key: run.clone(),
                binding: RunBinding::Task(task(1).parse()?),
                status: RunStatus::Queued,
                exit_class: None,
                salvaged: false,
                retry_of: None,
                interrupted_cause: None,
                worktree_disposition: None,
            }),
        };
        write(&state, Body::EntityCreated(created)).await?;
        let set = RunStatusSet::moved(run.clone(), RunStatus::Running, None);
        write(&state, Body::RunStatus(set)).await?;
        Ok((fixture, state, run))
    }

    /// The statuses recorded of `run`, in order.
    fn moves(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut moves = fixture.of("run.status")?;
        moves.retain(|set| set["run"] == run);
        Ok(moves)
    }

    /// Checks that `moves` are RUNNING and one CANCELLED.
    fn cancelled_once(moves: &[Value]) {
        let statuses: Vec<_> = moves.iter().map(|set| &set["status"]).collect();
        assert_eq!(statuses, ["RUNNING", "CANCELLED"], "{moves:?}");
        assert_eq!(moves[1]["exit_class"], "cancelled", "{moves:?}");
        assert_eq!(
            moves[1]["request"]["idempotency_key"],
            format!("cancel-{RUN}"),
            "{moves:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_a_running_run_without_a_worker_ends_it_once_and_frees_its_task() -> TestResult
    {
        let (fixture, state, _) = running().await?;
        let tree = eawf_git::worktree::ensure(
            &fixture.main,
            &fixture.worktree(&task(1)),
            &task(1).parse()?,
        )?;
        let unsaved = tree.path.join("unsaved.txt");
        fs::write(&unsaved, "unsaved\n")?;

        let (first, second) = tokio::join!(fixture.cancel(RUN), fixture.cancel(RUN));

        let (first, second) = (first?, second?);
        assert_eq!(first["status"], "CANCELLED", "{first}");
        assert_eq!(second["status"], "CANCELLED", "{second}");
        assert_ne!(first["replayed"], second["replayed"]);
        let other = fixture
            .call(
                "runtime.run.control.request",
                json!({"run": RUN, "control": "cancel", "idempotency_key": "another"}),
            )
            .await?;
        assert_eq!(other["errors"][0]["code"], "illegal_transition", "{other}");
        let again = fixture.cancel(RUN).await?;
        assert_eq!(again["status"], "CANCELLED", "{again}");
        assert_eq!(again["replayed"], true, "{again}");
        cancelled_once(&moves(&fixture, RUN)?);
        assert_eq!(fs::read_to_string(&unsaved)?, "unsaved\n");

        drop(state);
        let next = fixture.dispatch(&task(1)).await?;
        assert_eq!(next["run"], "RUN-00000002", "{next}");
        let mut live = fixture.hub.workers.live_runs();
        tokio::time::timeout(WAIT, live.wait_for(|count| *count == 0)).await??;
        // The jail-off back end the worker starts on runs on Linux only.
        if cfg!(target_os = "linux") {
            let ended = moves(&fixture, "RUN-00000002")?.pop();
            assert_eq!(ended.ok_or("no ending")?["status"], "COMPLETED");
        }
        assert_eq!(fs::read_to_string(&unsaved)?, "unsaved\n");
        Ok(())
    }

    /// Only on Linux can the hub find what an earlier one left running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_removes_a_run_home_only_once_no_process_can_use_it() -> TestResult {
        let (fixture, _state, _) = running().await?;
        let home = fixture.run_home(RUN);
        fs::create_dir_all(home.join("home"))?;

        let answer = fixture.cancel(RUN).await?;

        if cfg!(target_os = "linux") {
            assert_eq!(answer["status"], "CANCELLED", "{answer}");
            assert!(!home.exists(), "the Run home stays after its Run ended");
            cancelled_once(&moves(&fixture, RUN)?);
        } else {
            let error = &answer["errors"][0];
            assert_eq!(error["code"], "illegal_transition", "{answer}");
            assert!(error.to_string().contains("restart the hub"), "{answer}");
            assert!(home.join("home").is_dir());
            assert_eq!(moves(&fixture, RUN)?.len(), 1);
        }
        Ok(())
    }

    /// A process an earlier hub left in the scope of [`RUN`], killed however
    /// the test ends.
    #[cfg(target_os = "linux")]
    struct Left(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for Left {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Asked to end, says `t` and ends only once its input closes.
    #[cfg(target_os = "linux")]
    const STUBBORN: &str = "trap 'echo t; read x; exit 1' TERM; echo u; sleep 300 & wait";

    #[cfg(target_os = "linux")]
    impl Left {
        /// Starts the shell `script`, which says `u` first, and waits for
        /// that, so it runs in its scope then.
        fn start(fixture: &Fixture, script: &str) -> Result<Self, Box<dyn Error>> {
            use std::process::Stdio;

            let instance = &fixture.hub.workers.instance;
            let scope = eawf_jail::scope_unit(instance, &"ABC".parse()?, &RUN.parse()?, 1);
            let mut left = Self(
                eawf_layout::process::command(eawf_jail::linux::SYSTEMD_RUN)
                    .args(["--user", "--scope", "--quiet"])
                    .arg(format!("--unit={scope}"))
                    .args(["/bin/sh", "-c", script])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?,
            );
            let mut output = left.0.stdout.take().ok_or("no output")?;
            assert_eq!(said(&mut output)?, *b"u\n");
            left.0.stdout = Some(output);
            Ok(left)
        }

        /// Waits until a [`STUBBORN`] one was asked to end.
        async fn asked(&mut self) -> TestResult {
            let mut output = self.0.stdout.take().ok_or("no output")?;
            let asked = tokio::task::spawn_blocking(move || said(&mut output)).await??;
            assert_eq!(asked, *b"t\n");
            Ok(())
        }
    }

    /// The next line of `output`, of one character.
    #[cfg(target_os = "linux")]
    fn said(output: &mut std::process::ChildStdout) -> std::io::Result<[u8; 2]> {
        let mut line = [0; 2];
        std::io::Read::read_exact(output, &mut line)?;
        Ok(line)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_ends_the_worker_an_earlier_hub_left_before_its_run_home_goes() -> TestResult {
        let (fixture, state, _) = running().await?;
        let home = fixture.run_home(RUN);
        fs::create_dir_all(home.join("home"))?;
        let mut left = Left::start(&fixture, STUBBORN)?;
        let mut cancel = Box::pin(fixture.cancel(RUN));
        tokio::select! {
            answer = &mut cancel => return Err(format!("answered too early: {answer:?}").into()),
            asked = left.asked() => asked?,
        }

        // The worker still ends, and no other change waits for that.
        let alone = tokio::time::timeout(Duration::from_secs(5), state.mutating()).await;
        drop(alone.map_err(|_| "the stop holds the lock of the repository")?);
        assert!(home.is_dir(), "its Run home went before the worker");
        assert_eq!(moves(&fixture, RUN)?.len(), 1);

        drop(left.0.stdin.take());
        let answer = tokio::time::timeout(WAIT, cancel).await??;
        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        assert!(!left.0.wait()?.success());
        assert!(!home.exists(), "the Run home stays after its Run ended");
        cancelled_once(&moves(&fixture, RUN)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_decides_again_after_the_stop_of_a_worker() -> TestResult {
        let (fixture, state, run) = running().await?;
        let home = fixture.run_home(RUN);
        fs::create_dir_all(home.join("home"))?;
        let mut left = Left::start(&fixture, STUBBORN)?;
        let mut cancel = Box::pin(fixture.cancel(RUN));
        tokio::select! {
            answer = &mut cancel => return Err(format!("answered too early: {answer:?}").into()),
            asked = left.asked() => asked?,
        }
        let mut set = RunStatusSet::moved(run, RunStatus::Failed, None);
        set.exit_class = Some(RunExitClass::Crash);
        write(&state, Body::RunStatus(set)).await?;

        drop(left.0.stdin.take());
        let answer = tokio::time::timeout(WAIT, cancel).await??;
        let error = &answer["errors"][0];
        assert_eq!(error["code"], "illegal_transition", "{answer}");
        let moves = moves(&fixture, RUN)?;
        assert_eq!(moves.len(), 2, "{moves:?}");
        assert_eq!(moves[1]["status"], "FAILED", "{moves:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancel_gives_up_on_a_worker_that_does_not_end() -> TestResult {
        let (fixture, _state, _) = running().await?;
        let home = fixture.run_home(RUN);
        fs::create_dir_all(home.join("home"))?;
        let mut left = Left::start(&fixture, STUBBORN)?;
        let mut cancel = Box::pin(fixture.cancel(RUN));
        tokio::select! {
            answer = &mut cancel => return Err(format!("answered too early: {answer:?}").into()),
            asked = left.asked() => asked?,
        }

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(101)).await;
        let answer = cancel.await?;

        assert!(left.0.try_wait()?.is_none(), "the worker ended");
        let error = &answer["errors"][0];
        assert_eq!(error["code"], "illegal_transition", "{answer}");
        assert!(error.to_string().contains("restart the hub"), "{answer}");
        assert!(home.join("home").is_dir());
        assert_eq!(moves(&fixture, RUN)?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_waits_for_a_supervisor_that_takes_no_control_any_more() -> TestResult {
        for writes_its_ending in [true, false] {
            let (fixture, state, run) = running().await?;
            let channels = fixture.hub.workers.register(&run, state.project());
            // The supervisor is past its worker, and its ending is not
            // written.
            drop(channels.controls);
            let home = fixture.run_home(RUN);
            fs::create_dir_all(&home)?;
            let mut cancel = Box::pin(fixture.cancel(RUN));

            let early = tokio::time::timeout(NO_ANSWER, &mut cancel).await;
            assert!(early.is_err(), "answered before the supervisor: {early:?}");
            assert!(home.is_dir(), "the supervisor may still move its home");
            fs::remove_dir(&home)?;
            if writes_its_ending {
                let _alone = state.mutating().await;
                let mut set = RunStatusSet::moved(run.clone(), RunStatus::Failed, None);
                set.exit_class = Some(RunExitClass::Crash);
                write(&state, Body::RunStatus(set)).await?;
            }
            drop(channels.entry);

            let answer = tokio::time::timeout(WAIT, cancel).await??;
            let moves = moves(&fixture, RUN)?;
            if writes_its_ending {
                assert_eq!(
                    answer["errors"][0]["code"], "illegal_transition",
                    "{answer}"
                );
                assert_eq!(moves.len(), 2, "{moves:?}");
                assert_eq!(moves[1]["status"], "FAILED", "{moves:?}");
            } else {
                assert_eq!(answer["status"], "CANCELLED", "{answer}");
                cancelled_once(&moves);
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_goes_to_the_supervisor_that_registers_before_it_has_the_lock() -> TestResult {
        let (fixture, state, run) = running().await?;
        let alone = state.mutating().await;
        let mut cancel = Box::pin(fixture.cancel(RUN));
        // The cancel found no live Run and now waits for the lock.
        let early = tokio::time::timeout(NO_ANSWER, &mut cancel).await;
        assert!(early.is_err(), "answered without the lock: {early:?}");

        let mut channels = fixture.hub.workers.register(&run, state.project());
        drop(alone);
        let early = tokio::time::timeout(NO_ANSWER, &mut cancel).await;
        assert!(early.is_err(), "answered for the supervisor: {early:?}");
        let request = channels.controls.take_cancel();
        assert!(request.is_some(), "the supervisor got no cancel");
        assert_eq!(moves(&fixture, RUN)?.len(), 1);
        let mut set = RunStatusSet::moved(run, RunStatus::Cancelled, request);
        set.exit_class = Some(RunExitClass::Cancelled);
        write(&state, Body::RunStatus(set)).await?;
        channels.status.send_replace(RunStatus::Cancelled);

        let answer = tokio::time::timeout(WAIT, cancel).await??;
        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        cancelled_once(&moves(&fixture, RUN)?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_of_a_run_that_starts_is_one_ending_of_its_supervisor() -> TestResult {
        let fixture = Fixture::new("sleep", SUBSCRIPTION, 1, PLENTY_MB).await?;
        let dispatched = fixture.dispatch(&task(1)).await?;
        assert_eq!(dispatched["run"], RUN, "{dispatched}");

        let answer = fixture.cancel(RUN).await?;

        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        cancelled_once(&moves(&fixture, RUN)?);
        assert!(!fixture.run_home(RUN).exists());
        Ok(())
    }
}

/// A hub over one managed repository whose Runs launch the fake worker
/// with the jail off, and whose admission reads a memory the test sets.
#[cfg(test)]
pub(crate) mod testing {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use eawf_config::model::Provider;
    use eawf_jail::Confinement;
    use eawf_jail::env::HubEnv;
    use eawf_layout::{Class, Env, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind, System, User};
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::record::WriterInfo;
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{MB, Scheduler};
    use crate::ops::Call;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::{Hub, HubParts};
    use crate::transport::PeerIdentity;
    use crate::worker::supervise::{Launcher, WorkerProgram, Workers};

    pub(crate) type TestResult = Result<(), Box<dyn Error>>;

    /// A user layer that sets the Claude login.
    pub(crate) const SUBSCRIPTION: &str =
        "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n";

    /// The branch the fixture's main checkout has checked out.
    const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

    /// How long a test waits for a record or a Run's admission.
    pub(crate) const WAIT: Duration = Duration::from_secs(60);

    /// Stops the clock, which then moves only by `tokio::time::advance` until
    /// the returned sender drops. Needs a current-thread runtime.
    pub(crate) fn stop_clock() -> mpsc::Sender<()> {
        tokio::time::pause();
        // A blocking task that runs keeps the paused clock from jumping to
        // the next timer whenever the runtime is idle.
        let (release, held) = mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        release
    }

    /// The key of the fixture's Task number `number`, from 1.
    pub(crate) fn task(number: usize) -> String {
        format!("ABC-{number:04}")
    }

    pub(crate) struct Fixture {
        _root: TempDir,
        pub(crate) main: PathBuf,
        pub(crate) hub: Arc<Hub>,
        /// What [`Fixture::restart`] builds its hub from.
        #[cfg(target_os = "linux")]
        base: PathBuf,
        #[cfg(target_os = "linux")]
        scenario: String,
        memory_mb: Arc<AtomicU64>,
    }

    impl Fixture {
        /// A hub over the repository `ABC` holding the Tasks 1 to `tasks`,
        /// under the user layer `user_layer`, whose Runs play `scenario`
        /// and whose admission reads `memory_mb` MB available.
        pub(crate) async fn new(
            scenario: &str,
            user_layer: &str,
            tasks: usize,
            memory_mb: u64,
        ) -> Result<Self, Box<dyn Error>> {
            Self::with(scenario, user_layer, tasks, memory_mb, |_| ()).await
        }

        /// [`Fixture::new`] with the workers changed by `adjust` before the
        /// hub starts.
        pub(crate) async fn with(
            scenario: &str,
            user_layer: &str,
            tasks: usize,
            memory_mb: u64,
            adjust: impl FnOnce(&mut Workers),
        ) -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            // git cannot add a worktree under a Windows verbatim path.
            let base = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?);
            let main = base.join("ABC");
            fs::create_dir_all(&main)?;
            git(
                &main,
                &[
                    "init",
                    "--quiet",
                    &format!("--initial-branch={MILESTONE_BRANCH}"),
                ],
            )?;
            git(&main, &["config", "user.name", "eawf fixture"])?;
            git(&main, &["config", "user.email", ""])?;
            let repo = repo_at(&main);
            if let Some(folder) = repo.decisions().parent() {
                fs::create_dir_all(folder)?;
            }
            fs::write(repo.decisions(), "")?;
            fs::write(
                repo.config(),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
            fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
            git(&main, &["add", "--all"])?;
            git(&main, &["commit", "--quiet", "-m", "managed tree"])?;

            let common_dir = main.join(".git");
            let mut registry = Registry::default();
            registry.repos.insert(
                "ABC".to_owned(),
                RepoEntry {
                    code: "ABC".parse()?,
                    repo_id: repo_id(&common_dir)?,
                    main_root: main.clone(),
                    common_dir: Some(common_dir),
                    workspace: None,
                    registered_at: "2026-01-01T00:00:00Z".parse()?,
                },
            );
            let home = base.join("hub");
            fs::create_dir_all(&home)?;
            registry.write(&home.join(REGISTRY_FILE))?;

            let memory_mb = Arc::new(AtomicU64::new(memory_mb));
            let mut written = Ok(());
            let hub = hub_over(&base, scenario, &memory_mb, |workers| {
                written = user_file(&workers.user_config, user_layer)
                    .and_then(|()| fs::write(&workers.claude_token, "made-up-token"));
                adjust(workers);
            })?;
            written?;
            let fixture = Self {
                _root: root,
                main,
                hub,
                #[cfg(target_os = "linux")]
                base,
                #[cfg(target_os = "linux")]
                scenario: scenario.to_owned(),
                memory_mb,
            };
            for number in 1..=tasks {
                let key = task(number);
                let urn = Urn::new(UrnTarget::Entity {
                    workspace: "ABC".parse()?,
                    project: "ABC".parse()?,
                    repository: "ABC".parse()?,
                    key: EntityKey::Task(key.parse()?),
                })?;
                let created = fixture
                    .call(
                        "domain.task.create",
                        json!({
                            "urn": urn.to_string(),
                            "expected_revision": 0,
                            "idempotency_key": format!("task-{key}"),
                            "actor": "operator:OP-0001",
                            "spec": {"key": key, "title": "Do the work", "intent": "The work."},
                        }),
                    )
                    .await?;
                if created["status"] != "ok" {
                    return Err(format!("{key} was not created: {created}").into());
                }
            }
            Ok(fixture)
        }

        /// Puts a new hub over the same folders in place of this one, whose
        /// drain stopped every writer, and recovers it as at boot.
        #[cfg(target_os = "linux")]
        pub(crate) async fn restart(&mut self) -> TestResult {
            let certified = self.hub.workers.certified.clone();
            self.hub = hub_over(&self.base, &self.scenario, &self.memory_mb, |workers| {
                workers.certified = certified;
            })?;
            crate::recovery::at_boot(&self.hub).await;
            Ok(())
        }

        /// Sets the available memory admission reads, in MB.
        pub(crate) fn set_memory_mb(&self, memory_mb: u64) {
            self.memory_mb.store(memory_mb, Ordering::SeqCst);
        }

        /// Calls `method` with `params` from the main checkout.
        pub(crate) async fn call(
            &self,
            method: &str,
            mut params: Value,
        ) -> Result<Value, Box<dyn Error>> {
            params["cwd"] = json!(self.main);
            Ok(self
                .hub
                .dispatch
                .call(
                    method,
                    Call {
                        hub: Arc::clone(&self.hub),
                        params,
                    },
                )
                .await?)
        }

        /// Dispatches the Task `task` and returns the answer.
        pub(crate) async fn dispatch(&self, task: &str) -> Result<Value, Box<dyn Error>> {
            self.call(
                "runtime.task.dispatch",
                json!({"task": task, "idempotency_key": format!("dispatch-{task}")}),
            )
            .await
        }

        /// Cancels the live Run `run`.
        pub(crate) async fn cancel(&self, run: &str) -> Result<Value, Box<dyn Error>> {
            self.call(
                "runtime.run.control.request",
                json!({"run": run, "control": "cancel", "idempotency_key": format!("cancel-{run}")}),
            )
            .await
        }

        /// Reads the admission queue of the repository.
        pub(crate) async fn queue(&self) -> Result<Value, Box<dyn Error>> {
            self.call("runtime.dispatch.queue.read", json!({})).await
        }

        /// The data of every record of `kind` in the repository's logs.
        pub(crate) fn of(&self, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            let log = repo_at(&self.main).runtime_path(RuntimeKind::Log);
            let mut records = Vec::new();
            for entry in fs::read_dir(log)? {
                let text = fs::read_to_string(entry?.path())?;
                // The writer may be in the middle of the last line.
                let whole = text.rfind('\n').map_or("", |end| &text[..end]);
                for line in whole.lines() {
                    let record: Value = serde_json::from_str(line)?;
                    if record["kind"] == kind {
                        records.push(record["data"].clone());
                    }
                }
            }
            Ok(records)
        }

        /// The Run home of `run`.
        pub(crate) fn run_home(&self, run: &str) -> PathBuf {
            self.hub.workers.runs.join(format!("ABC-{run}"))
        }

        /// The worktree of the Task `task`.
        pub(crate) fn worktree(&self, task: &str) -> PathBuf {
            repo_at(&self.main).worktree(&task.to_lowercase())
        }
    }

    /// Writes the user file `path` holding `layer`.
    fn user_file(path: &Path, layer: &str) -> std::io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(path, layer)
    }

    /// A hub over the folders of a fixture in `base`, whose Runs play
    /// `scenario`, whose admission reads `memory_mb` and whose workers
    /// `adjust` changed.
    fn hub_over(
        base: &Path,
        scenario: &str,
        memory_mb: &Arc<AtomicU64>,
        adjust: impl FnOnce(&mut Workers),
    ) -> Result<Arc<Hub>, Box<dyn Error>> {
        // Every process of the user shares its systemd scopes, which
        // recovery stops by instance and Run.
        let instance = Instance::parse(&format!("adm-{}", std::process::id()))?;
        let identity = Identity::running(instance.clone(), base.join("hub"));
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", base.join("hub"))]
                .into_iter()
                .collect::<Env>(),
            home: base.join("operator"),
        };
        let mut workers = Workers::new(&identity, &user, HubEnv::new());
        workers.launcher = Launcher::Program(WorkerProgram {
            program: fake_worker()?.into_os_string(),
            args: vec![scenario.into()],
            folders: Vec::new(),
            contract: None,
        });
        workers.confinement = Confinement::Off;
        workers.certified = vec![Provider::Claude];
        adjust(&mut workers);
        let reading = Arc::clone(memory_mb);
        let repos = Repos::new(Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance,
        }));
        Ok(Arc::new(Hub::new(HubParts {
            workers,
            scheduler: Scheduler::new(move || Ok(reading.load(Ordering::SeqCst) * MB)),
            ..HubParts::new(PeerIdentity::Uid(0), repos, RegistryTask::load(identity))
        })))
    }

    /// The Run of each queue entry whose status is `status`.
    pub(crate) fn runs_with(queue: &Value, status: &str) -> Vec<String> {
        queue["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|run| run["status"] == status)
            .filter_map(|run| run["run"].as_str().map(str::to_owned))
            .collect()
    }

    fn git(dir: &Path, args: &[&str]) -> TestResult {
        let output = eawf_layout::process::command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(())
    }

    fn repo_at(dir: &Path) -> Repo {
        Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        }
    }

    /// The fake worker of eawf-testkit, built into the profile folder of
    /// this test binary: the folder above it that holds `eawfd`.
    pub(crate) fn fake_worker() -> Result<PathBuf, Box<dyn Error>> {
        let exe = std::env::current_exe()?;
        let eawfd = format!("eawfd{}", std::env::consts::EXE_SUFFIX);
        let profile = exe
            .ancestors()
            .skip(1)
            .find(|folder| folder.join(&eawfd).is_file())
            .ok_or("no folder above the test binary holds eawfd")?;
        Ok(eawf_testkit::binary::sibling("fake-worker", profile)?)
    }
}
