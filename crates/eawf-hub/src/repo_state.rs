//! The repositories the hub has loaded: each is recovered on the first
//! request that names it, then served from memory by its writer and entity
//! index, and dropped after it goes unrequested for [`IDLE_DROP`]. No
//! repository is touched before a request names it.
//!
//! Recovery takes the store's writer lock, refuses a store whose format
//! this build cannot read before anything is cut or written, checks the
//! last line of each log segment and cuts a torn tail, replays the `state`
//! stream into the index and loads the seals and the Decision file. A
//! request for a repository that is still recovering waits for it at most
//! [`READY_WAIT`].
//!
//! The hub holds one file watch for all its repositories. A recovered
//! repository in git gets a git observer on it, whose ref snapshot every
//! git-derived read takes; closing or dropping the repository drops its
//! watches. A shadow import gets none.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use eawf_layout::{CacheKind, Repo, RuntimeKind};
use eawf_model::error::ErrorCode;
use eawf_model::keys::ProjectCode;
use eawf_store::committed;
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord, replay_runs};
use eawf_store::record::{Kind, WriterInfo};
use eawf_store::writer::Probe;
use tokio::sync::{Semaphore, watch};

use crate::bus::Bus;
use crate::git_observer::{GIT_CALLS_PER_HUB, GitObserver};
use crate::index::{Index, RunsLoaded};
use crate::shadow::Shadows;
use crate::snapshot::{self, STATUS_FILE};
use crate::watcher::FileWatch;
use crate::writer::{Acknowledgement, BoxedProbe, RepoWriter};

/// The longest a request waits for a repository that is recovering.
pub const READY_WAIT: Duration = Duration::from_secs(30);

/// How long a loaded repository goes unrequested before its writer and
/// index are dropped.
pub const IDLE_DROP: Duration = Duration::from_secs(30 * 60);

/// The longest pause between two looks for idle repositories.
const SWEEP_MAX: Duration = Duration::from_secs(60);

/// Builds the probe each new writer thread reports to.
pub type ProbeFactory = Arc<dyn Fn(&ProjectCode) -> Box<dyn Probe> + Send + Sync>;

/// How the hub loads and keeps repositories.
#[derive(Clone)]
pub struct Settings {
    /// The running binary, named in every segment header it opens and in
    /// a format refusal.
    pub writer: WriterInfo,
    /// The longest a request waits for a recovering repository;
    /// [`READY_WAIT`].
    pub ready_wait: Duration,
    /// How long a repository goes unrequested before it is dropped;
    /// [`IDLE_DROP`].
    pub idle_drop: Duration,
    /// The shortest time between two snapshot rewrites;
    /// [`snapshot::PACE`].
    pub snapshot_pace: Duration,
    /// Builds the probe of each writer thread; production's probe does
    /// nothing.
    pub probe: ProbeFactory,
}

impl Settings {
    /// Returns the production settings for the binary `writer`.
    #[must_use]
    pub fn new(writer: WriterInfo) -> Self {
        Self {
            writer,
            ready_wait: READY_WAIT,
            idle_drop: IDLE_DROP,
            snapshot_pace: snapshot::PACE,
            probe: Arc::new(|_| Box::new(())),
        }
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("writer", &self.writer)
            .field("ready_wait", &self.ready_wait)
            .field("idle_drop", &self.idle_drop)
            .field("snapshot_pace", &self.snapshot_pace)
            .finish_non_exhaustive()
    }
}

/// Why a request could not reach its repository.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepoError {
    /// Recovery refused the store or failed; nothing was written past a
    /// cut torn tail. A format refusal is
    /// [`StoreError::FormatNewer`] or [`StoreError::FormatOlder`].
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The repository was still recovering when the wait ran out; the
    /// recovery goes on and a later request waits again.
    #[error("{project} is still recovering after {} s; retry", .waited.as_secs())]
    NotReady {
        /// The repository.
        project: ProjectCode,
        /// How long the request waited.
        waited: Duration,
    },
    /// The hub is draining: it stops every writer and exits, and recovers
    /// no repository meanwhile.
    #[error("the hub is draining; retry once it restarts")]
    Draining,
}

impl RepoError {
    /// Returns the refusal code; its exit status follows from
    /// [`ErrorCode::exit`]: 6 for a format refusal, 4 for a wait that ran
    /// out or a draining hub.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Store(error) => error.code(),
            Self::NotReady { .. } | Self::Draining => ErrorCode::HubUnreachable,
        }
    }
}

/// Where a loaded repository stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Its recovery, or the drop of its idle writer, is running; requests
    /// wait.
    Recovering,
    /// Its writer and index serve requests.
    Ready,
}

/// One recovered repository: its writer and its index. Its snapshot
/// writer runs as a task of its own and ends after the writer does.
#[derive(Debug)]
pub struct RepoState {
    project: ProjectCode,
    /// The tree the state is read from and written to.
    repo: Repo,
    index: Arc<RwLock<Index>>,
    /// `None` for a read-only state, which takes no record.
    writer: Option<RepoWriter>,
    bus: Arc<Bus>,
    /// The ref snapshot's observer; `None` for a shadow import and for a
    /// tree that was outside git when it loaded.
    git: Option<GitObserver>,
    last_request: Mutex<Instant>,
    mutations: tokio::sync::Mutex<()>,
    /// Where the drain of the hub that loaded it stands; the sender is gone
    /// for a read-only state, which no drain waits for.
    drain: watch::Receiver<Drain>,
}

impl RepoState {
    /// Returns a state served from `index` alone, with no writer, for the
    /// project `project` in the tree `repo`: a shadow import, which
    /// nothing writes.
    pub(crate) fn read_only(project: ProjectCode, repo: Repo, index: Index) -> Self {
        Self {
            project,
            repo,
            index: Arc::new(RwLock::new(index)),
            writer: None,
            bus: Arc::new(Bus::default()),
            git: None,
            last_request: Mutex::new(Instant::now()),
            mutations: tokio::sync::Mutex::new(()),
            drain: watch::channel(Drain::Serving).1,
        }
    }

    /// Returns a wait for the hub's drain to begin, which holds nothing of
    /// the state: whoever keeps the state while it waits for something else
    /// lets go of it then, as the drain waits for its last holder.
    pub(crate) fn draining(&self) -> impl Future<Output = ()> + Send + use<> {
        draining(self.drain.clone())
    }

    /// Returns the repository's project code.
    #[must_use]
    pub const fn project(&self) -> &ProjectCode {
        &self.project
    }

    /// Returns the tree the state serves: the main checkout of a
    /// registered repository, or the folder of a shadow import. A read of
    /// the repository's files takes them from here.
    #[must_use]
    pub const fn repo(&self) -> &Repo {
        &self.repo
    }

    /// Returns the bus carrying each record the writer commits, in commit
    /// order.
    #[must_use]
    pub const fn bus(&self) -> &Arc<Bus> {
        &self.bus
    }

    /// Returns the observer of the repository's refs and heads, watched
    /// through the hub's one file watch; `None` for a shadow import and
    /// for a tree that was outside git when it loaded.
    #[must_use]
    pub const fn git(&self) -> Option<&GitObserver> {
        self.git.as_ref()
    }

    /// Runs `read` on the index. The index is locked for the call only, so
    /// `read` must not wait on anything.
    pub fn read<T>(&self, read: impl FnOnce(&Index) -> T) -> T {
        read(&self.index.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Loads the repository's `run` stream into its index on its first
    /// use, under the mutation guard, so no mutation writes while it is
    /// read; a later call returns at once. Callers that hold the guard use
    /// [`RepoState::load_runs_locked`].
    ///
    /// Returns the proof the index's Run accessors take.
    ///
    /// # Errors
    ///
    /// As [`RepoState::load_runs_locked`].
    pub async fn load_runs(&self) -> Result<RunsLoaded, StoreError> {
        if let Some(runs) = self.read(Index::runs_loaded) {
            return Ok(runs);
        }
        let alone = self.mutating().await;
        self.load_runs_locked(&alone).await
    }

    /// Loads the repository's `run` stream into its index unless it is
    /// loaded, for a caller holding the mutation guard `_alone`. Every
    /// `run` segment is read in full on the blocking pool; the stream
    /// holds Run status moves only.
    ///
    /// Returns the proof the index's Run accessors take.
    ///
    /// # Errors
    ///
    /// Returns the refusal of [`replay_runs`]: [`StoreError::Chain`] for
    /// an unreadable line or a `seq` gap, [`StoreError::Io`] for a segment
    /// that cannot be read; and [`StoreError::WriterStopped`] when the
    /// read panicked. The stream stays deferred, so the next use tries
    /// again.
    pub async fn load_runs_locked(
        &self,
        _alone: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<RunsLoaded, StoreError> {
        if let Some(runs) = self.read(Index::runs_loaded) {
            return Ok(runs);
        }
        let log_dir = self
            .repo
            .runtime(RuntimeKind::Log)
            .map_err(|error| StoreError::Io {
                path: self.repo.main_root.clone(),
                reason: error.to_string(),
            })?;
        let records = tokio::task::spawn_blocking(move || {
            let mut records = Vec::new();
            replay_runs(&log_dir, |record| records.push(record)).map(|()| records)
        })
        .await
        .map_err(|_| StoreError::WriterStopped)??;
        Ok(self
            .index
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .load_runs(records))
    }

    /// Queues `record` on the repository's writer.
    ///
    /// Returns its [`Acknowledgement`], ready once the record's group is
    /// synced and the index holds it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Busy`], exit 3, when 4,096 messages are
    /// queued, and [`StoreError::WriterStopped`] when the writer ended or
    /// the state is read-only; the record is not queued.
    pub fn submit(&self, record: NewRecord) -> Result<Acknowledgement, StoreError> {
        self.touch();
        self.writer
            .as_ref()
            .ok_or(StoreError::WriterStopped)?
            .submit(record)
    }

    /// Holds the repository's mutations one at a time: a mutation reads
    /// the index, decides, and waits for its record's acknowledgement
    /// under the guard, so no other mutation decides on an index it is
    /// about to change.
    pub async fn mutating(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutations.lock().await
    }

    fn touch(&self) {
        *self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn idle_since(&self) -> Instant {
        *self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Commits what is queued and ends the writer, which releases the
    /// store's lock. The snapshot writer ends on its own once it has
    /// written the last change.
    fn stop(self) {
        if let Some(writer) = self.writer {
            writer.stop();
        }
    }
}

/// What a waiting request learns of a repository being recovered or
/// dropped.
#[derive(Debug, Clone)]
enum Progress {
    /// Still running.
    Running,
    /// Recovered.
    Ready(Arc<RepoState>),
    /// Recovery refused the store or failed.
    Refused(RepoError),
    /// The idle writer is dropped; the request recovers it again.
    Gone,
}

/// The slot of one loaded repository.
#[derive(Debug)]
enum Slot {
    /// Recovery or an idle drop is running; its outcome is sent here.
    Pending(watch::Receiver<Progress>),
    /// Recovered and serving.
    Ready(Arc<RepoState>),
}

/// The repositories of one hub.
#[derive(Debug)]
pub struct Repos {
    settings: Settings,
    slots: Mutex<HashMap<ProjectCode, Slot>>,
    /// Whether a drain began or finished; changed only under `slots`.
    drain: watch::Sender<Drain>,
    /// The shadow imports served read-only, which no slot holds.
    shadows: Shadows,
    /// The hub's one file watch; `None` on a host without one, where the
    /// git observers rely on a read re-checking a snapshot older than
    /// 2 s.
    watch: Option<FileWatch>,
    /// Bounds the git commands of every observer together.
    git: Arc<Semaphore>,
}

/// What recovery hands back from the blocking pool.
struct Recovered {
    index: Index,
    log: Log,
    snapshot: PathBuf,
}

impl Repos {
    /// Starts with no repository loaded, opens the hub's file watch with
    /// no watches yet, and starts the task that drops idle repositories,
    /// which ends with the returned value. Must be called on the hub
    /// runtime.
    #[must_use]
    pub fn new(settings: Settings) -> Arc<Self> {
        let every = settings.idle_drop.min(SWEEP_MAX);
        let watch = match FileWatch::start() {
            Ok(watch) => Some(watch),
            Err(error) => {
                if error.kind() != io::ErrorKind::Unsupported {
                    tracing::warn!(%error, "no file watch; git reads re-check snapshots older than 2 s");
                }
                None
            }
        };
        let repos = Arc::new(Self {
            settings,
            slots: Mutex::new(HashMap::new()),
            drain: watch::Sender::new(Drain::Serving),
            shadows: Shadows::default(),
            watch,
            git: Arc::new(Semaphore::new(GIT_CALLS_PER_HUB)),
        });
        let weak = Arc::downgrade(&repos);
        tokio::spawn(sweep_every(weak, every));
        repos
    }

    /// Returns the repository `project`, whose main checkout `repo` names,
    /// recovering it first when no request has loaded it, or waiting for
    /// its recovery when one is running.
    ///
    /// # Errors
    ///
    /// Returns [`RepoError::Store`] when recovery refuses the store or
    /// fails, among them [`StoreError::FormatNewer`] and
    /// [`StoreError::FormatOlder`] with nothing written and no writer
    /// started, and [`StoreError::WriterStopped`] when the recovery task
    /// ended without an answer; [`RepoError::NotReady`] when recovery is
    /// still running after [`Settings::ready_wait`]; [`RepoError::Draining`]
    /// once [`Repos::drain`] has begun.
    pub async fn open(
        self: &Arc<Self>,
        project: &ProjectCode,
        repo: &Repo,
    ) -> Result<Arc<RepoState>, RepoError> {
        let deadline = tokio::time::Instant::now() + self.settings.ready_wait;
        loop {
            let mut progress = {
                let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
                if self.is_draining() {
                    return Err(RepoError::Draining);
                }
                match slots.get(project) {
                    Some(Slot::Ready(state)) => {
                        state.touch();
                        return Ok(Arc::clone(state));
                    }
                    Some(Slot::Pending(progress)) => progress.clone(),
                    None => {
                        let (sender, progress) = watch::channel(Progress::Running);
                        slots.insert(project.clone(), Slot::Pending(progress.clone()));
                        tokio::spawn(Arc::clone(self).recover(
                            project.clone(),
                            repo.clone(),
                            sender,
                        ));
                        progress
                    }
                }
            };
            let settled = tokio::time::timeout_at(
                deadline,
                progress.wait_for(|progress| !matches!(progress, Progress::Running)),
            )
            .await;
            let outcome = match settled {
                Err(_) => {
                    return Err(RepoError::NotReady {
                        project: project.clone(),
                        waited: self.settings.ready_wait,
                    });
                }
                Ok(Err(_)) => return Err(StoreError::WriterStopped.into()),
                Ok(Ok(outcome)) => outcome.clone(),
            };
            match outcome {
                Progress::Ready(state) => {
                    state.touch();
                    return Ok(state);
                }
                Progress::Refused(error) => return Err(error),
                Progress::Running | Progress::Gone => {}
            }
        }
    }

    /// Returns the shadow imports this hub serves read-only.
    #[must_use]
    pub const fn shadows(&self) -> &Shadows {
        &self.shadows
    }

    /// Returns every loaded repository with its phase, in no set order.
    #[must_use]
    pub fn loaded(&self) -> Vec<(ProjectCode, Phase)> {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(project, slot)| {
                let phase = match slot {
                    Slot::Pending(_) => Phase::Recovering,
                    Slot::Ready(_) => Phase::Ready,
                };
                (project.clone(), phase)
            })
            .collect()
    }

    /// Recovers `project` on the blocking pool, starts its writer and
    /// snapshot writer, and sends the outcome to every waiting request. A
    /// refused or failed recovery leaves no slot, so the next request
    /// tries again.
    async fn recover(
        self: Arc<Self>,
        project: ProjectCode,
        repo: Repo,
        sender: watch::Sender<Progress>,
    ) {
        let started = Instant::now();
        let writer = self.settings.writer.clone();
        let code = project.clone();
        let served = repo.clone();
        let recovered =
            tokio::task::spawn_blocking(move || recover_store(&repo, code, writer)).await;
        let outcome = match recovered {
            Ok(Ok(recovered)) => {
                let git = self.observe(&project, &served.main_root).await;
                match self.start(&project, served, recovered, git) {
                    Ok(state) => {
                        state.read(|index| {
                            tracing::info!(
                                project = project.as_str(),
                                entities = index.count(Kind::LegacyEntity),
                                seq = index.last_seq(),
                                elapsed_ms = started.elapsed().as_millis(),
                                "repository ready"
                            );
                        });
                        Progress::Ready(state)
                    }
                    Err(error) => Progress::Refused(error.into()),
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(project = project.as_str(), %error, "repository refused");
                Progress::Refused(error.into())
            }
            Err(error) => {
                tracing::warn!(project = project.as_str(), %error, "recovery did not finish");
                Progress::Refused(StoreError::WriterStopped.into())
            }
        };
        {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            match &outcome {
                Progress::Ready(state) => {
                    slots.insert(project, Slot::Ready(Arc::clone(state)));
                }
                Progress::Running | Progress::Refused(_) | Progress::Gone => {
                    slots.remove(&project);
                }
            }
        }
        sender.send_replace(outcome);
    }

    /// Starts the git observer of the tree `main_root` on the hub's file
    /// watch; `None` when the tree is outside git, whose reads then name
    /// no git facts.
    async fn observe(&self, project: &ProjectCode, main_root: &Path) -> Option<GitObserver> {
        match GitObserver::start(main_root, self.watch.as_ref(), Arc::clone(&self.git)).await {
            Ok(observer) => Some(observer),
            Err(error) => {
                tracing::info!(project = project.as_str(), %error, "no ref snapshot");
                None
            }
        }
    }

    /// Starts the writer and the snapshot writer of the recovered store of
    /// `repo`, the tree the returned state serves, whose refs `git`
    /// observes.
    fn start(
        &self,
        project: &ProjectCode,
        repo: Repo,
        recovered: Recovered,
        git: Option<GitObserver>,
    ) -> Result<Arc<RepoState>, StoreError> {
        let Recovered {
            index,
            log,
            snapshot,
        } = recovered;
        let index = Arc::new(RwLock::new(index));
        let (changes, notices) = watch::channel(());
        let probe = BoxedProbe((self.settings.probe)(project));
        let bus = Arc::new(Bus::default());
        let writer = RepoWriter::start(
            log,
            project,
            &repo.main_root,
            probe,
            Arc::clone(&index),
            changes,
            Arc::clone(&bus),
        )?;
        snapshot::spawn(
            snapshot,
            project.clone(),
            Arc::clone(&index),
            notices,
            self.settings.snapshot_pace,
        );
        Ok(Arc::new(RepoState {
            project: project.clone(),
            repo,
            index,
            writer: Some(writer),
            bus,
            git,
            last_request: Mutex::new(Instant::now()),
            mutations: tokio::sync::Mutex::new(()),
            drain: self.drain.subscribe(),
        }))
    }

    /// Drops every ready repository unrequested for
    /// [`Settings::idle_drop`] that no request holds: its slot turns
    /// pending, so a request arriving meanwhile waits, and once the writer
    /// has committed its queue and released the store's lock the slot is
    /// removed and the waiting requests recover it again.
    fn sweep(self: &Arc<Self>) {
        let now = Instant::now();
        self.shadows.sweep(now, self.settings.idle_drop);
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let idle: Vec<ProjectCode> = slots
            .iter()
            .filter_map(|(project, slot)| match slot {
                Slot::Ready(state)
                    if Arc::strong_count(state) == 1
                        && now.duration_since(state.idle_since()) >= self.settings.idle_drop =>
                {
                    Some(project.clone())
                }
                Slot::Ready(_) | Slot::Pending(_) => None,
            })
            .collect();
        for project in idle {
            let (sender, progress) = watch::channel(Progress::Running);
            let Some(Slot::Ready(state)) = slots.insert(project.clone(), Slot::Pending(progress))
            else {
                continue;
            };
            let repos = Arc::clone(self);
            tokio::spawn(async move {
                let stopped = tokio::task::spawn_blocking(move || {
                    // The slot held the only reference, so no request can
                    // hold the state; a failed unwrap only drops it.
                    if let Ok(state) = Arc::try_unwrap(state) {
                        state.stop();
                    }
                })
                .await;
                if let Err(error) = stopped {
                    tracing::warn!(project = project.as_str(), %error, "idle writer stop did not finish");
                }
                repos
                    .slots
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&project);
                sender.send_replace(Progress::Gone);
                tracing::info!(project = project.as_str(), "idle repository dropped");
            });
        }
    }
}

/// The pause between two looks at whether the requests holding a closing
/// repository are done.
const RELEASE_POLL: Duration = Duration::from_millis(5);

impl Repos {
    /// Stops the writer of `project` when this hub runs one, after the
    /// requests holding it are done, so the store's writer lock is free;
    /// a repository not loaded needs nothing stopped.
    ///
    /// Returns a [`Closed`] that keeps the repository from being recovered
    /// again until it is dropped: a request arriving meanwhile waits, then
    /// recovers it anew.
    ///
    /// # Errors
    ///
    /// Returns [`RepoError::NotReady`] when a recovery or a request still
    /// holds the repository after [`Settings::ready_wait`]; the writer is
    /// then left running.
    pub(crate) async fn close(
        self: &Arc<Self>,
        project: &ProjectCode,
    ) -> Result<Closed, RepoError> {
        let deadline = tokio::time::Instant::now() + self.settings.ready_wait;
        let not_ready = || RepoError::NotReady {
            project: project.clone(),
            waited: self.settings.ready_wait,
        };
        loop {
            let (sender, progress) = watch::channel(Progress::Running);
            let found = {
                let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
                match slots.remove(project) {
                    None => {
                        slots.insert(project.clone(), Slot::Pending(progress));
                        None
                    }
                    Some(Slot::Pending(other)) => {
                        slots.insert(project.clone(), Slot::Pending(other.clone()));
                        Some(Err(other))
                    }
                    Some(Slot::Ready(state)) => {
                        slots.insert(project.clone(), Slot::Pending(progress));
                        Some(Ok(state))
                    }
                }
            };
            let mut waiting = match found {
                None => return Ok(self.closed(project, sender)),
                Some(Err(other)) => other,
                Some(Ok(state)) => {
                    let wait_until = deadline.into_std();
                    let stopped =
                        tokio::task::spawn_blocking(move || stop_when_released(state, wait_until))
                            .await;
                    return match stopped {
                        Ok(Ok(())) => Ok(self.closed(project, sender)),
                        Err(_) => {
                            // The stop panicked: the repository is gone and
                            // the next request recovers it.
                            drop(self.closed(project, sender));
                            Err(StoreError::WriterStopped.into())
                        }
                        Ok(Err(state)) => {
                            self.slots
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(project.clone(), Slot::Ready(Arc::clone(&state)));
                            sender.send_replace(Progress::Ready(state));
                            Err(not_ready())
                        }
                    };
                }
            };
            let settled = tokio::time::timeout_at(
                deadline,
                waiting.wait_for(|progress| !matches!(progress, Progress::Running)),
            )
            .await;
            if settled.is_err() {
                return Err(not_ready());
            }
        }
    }

    /// Returns the guard of a closed `project` whose waiters hear from
    /// `sender`.
    fn closed(self: &Arc<Self>, project: &ProjectCode, sender: watch::Sender<Progress>) -> Closed {
        Closed {
            repos: Arc::clone(self),
            project: project.clone(),
            sender,
        }
    }
}

/// A repository whose writer [`Repos::close`] stopped. While it lives no
/// request recovers the repository; dropping it lets the waiting requests
/// recover it again.
#[derive(Debug)]
pub(crate) struct Closed {
    repos: Arc<Repos>,
    project: ProjectCode,
    sender: watch::Sender<Progress>,
}

impl Drop for Closed {
    fn drop(&mut self) {
        self.repos
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.project);
        self.sender.send_replace(Progress::Gone);
    }
}

/// Where the hub's drain stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drain {
    /// No drain has begun; repositories are recovered on request.
    Serving,
    /// A drain is stopping the writers; every open is refused.
    Draining,
    /// Every writer is stopped.
    Drained,
}

impl Repos {
    /// Refuses every later [`Repos::open`] with [`RepoError::Draining`],
    /// then closes every loaded repository, each once the requests holding
    /// it are done, so every queued record is committed and every store
    /// lock released when it returns. A second call waits for the first.
    pub async fn drain(self: &Arc<Self>) {
        let begun = {
            let _slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            self.drain.send_if_modified(|drain| {
                let serving = *drain == Drain::Serving;
                if serving {
                    *drain = Drain::Draining;
                }
                serving
            })
        };
        if !begun {
            self.drained().await;
            return;
        }
        let mut closed = Vec::new();
        loop {
            let loaded: Vec<ProjectCode> = self
                .loaded()
                .into_iter()
                .map(|(project, _)| project)
                .filter(|project| {
                    !closed
                        .iter()
                        .any(|guard: &Closed| guard.project == *project)
                })
                .collect();
            if loaded.is_empty() {
                break;
            }
            for project in loaded {
                match self.close(&project).await {
                    Ok(guard) => closed.push(guard),
                    // A request still holds it; the next pass waits again.
                    Err(error) => {
                        tracing::warn!(project = project.as_str(), %error, "drain waits");
                    }
                }
            }
        }
        drop(closed);
        self.drain.send_replace(Drain::Drained);
        tracing::info!("every writer stopped");
    }

    /// Returns whether [`Repos::drain`] has begun.
    pub(crate) fn is_draining(&self) -> bool {
        *self.drain.borrow() != Drain::Serving
    }

    /// Returns once [`Repos::drain`] has begun; never when none does.
    pub(crate) async fn draining(&self) {
        draining(self.drain.subscribe()).await;
    }

    /// Returns once [`Repos::drain`] has stopped every writer; never when
    /// no drain begins.
    pub async fn drained(&self) {
        let mut drain = self.drain.subscribe();
        // The sender lives as long as `self`, so the wait ends only by the
        // drain finishing.
        let _ = drain.wait_for(|drain| *drain == Drain::Drained).await;
    }
}

/// Returns once `drain` leaves [`Drain::Serving`]; never when its sender is
/// gone before.
async fn draining(mut drain: watch::Receiver<Drain>) {
    if drain
        .wait_for(|drain| *drain != Drain::Serving)
        .await
        .is_err()
    {
        std::future::pending().await
    }
}

/// Stops the writer of `state` once no request holds it, polling until
/// `deadline`; returns `state` when a request still holds it then.
fn stop_when_released(mut state: Arc<RepoState>, deadline: Instant) -> Result<(), Arc<RepoState>> {
    loop {
        match Arc::try_unwrap(state) {
            Ok(owned) => {
                owned.stop();
                return Ok(());
            }
            Err(shared) if Instant::now() >= deadline => return Err(shared),
            Err(shared) => {
                state = shared;
                std::thread::sleep(RELEASE_POLL);
            }
        }
    }
}

/// Looks for idle repositories every `every` until the hub's repositories
/// are dropped.
async fn sweep_every(repos: Weak<Repos>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let Some(repos) = repos.upgrade() else {
            return;
        };
        repos.sweep();
    }
}

/// Opens and recovers the store of `repo` as `writer`: takes the writer
/// lock, refuses a format outside this build's range before anything is
/// cut or written, cuts a torn tail, replays the `state` stream into a new
/// index and loads the seals and the Decision file into it. The `run`
/// stream stays on disk until [`RepoState::load_runs`] takes it on its
/// first use.
fn recover_store(
    repo: &Repo,
    project: ProjectCode,
    writer: WriterInfo,
) -> Result<Recovered, StoreError> {
    let mut index = Index::default();
    index.defer_runs();
    let log = Log::open(repo, project, writer, |record| index.apply(record))?;
    let committed = committed::read_committed(repo)?;
    index.load_committed(committed.seals, committed.decisions);
    let snapshot = repo
        .cache(CacheKind::Snapshot)
        .map_err(|error| StoreError::Io {
            path: repo.main_root.clone(),
            reason: error.to_string(),
        })?
        .join(STATUS_FILE);
    Ok(Recovered {
        index,
        log,
        snapshot,
    })
}
