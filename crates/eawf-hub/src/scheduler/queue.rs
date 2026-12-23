//! The queue of Runs waiting for admission, each with its wait cause.
//!
//! A dispatch hands its QUEUED Run to [`Scheduler::submit`], which starts
//! its supervisor at once when admission lets it, and keeps it otherwise.
//! While any Run waits, one retry task asks admission again every 30 s and
//! as soon as a Run ends. A Run that has waited 10 minutes while no worker
//! Run was live files one `admission_waiting` notice, cleared when it
//! starts.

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
use eawf_model::runtime_ops::{AdmissionReading, AdmissionWait, QueuedRun};
use eawf_model::seal::UtcTimestamp;
use eawf_model::status::RunStatus;
use eawf_model::urn::{EntityKey, Urn, UrnError, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::log::{NewRecord, replay_runs};
use eawf_store::record::{Body, Notice, Payload, Record, Usage};
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::admission::{self, MemoryShort, RESERVE_MB, REVIEWER_SLOT_MB};
use super::login::{self, Logins};
use crate::notice::{self, Cause};
use crate::ops::domain::refusal;
use crate::ops::stalls::Stalls;
use crate::registry::{self, Refusal};
use crate::repo_state::RepoState;
use crate::server::Hub;
use crate::worker::supervise::{self, Channels, Start};

/// How often a waiting Run is asked about again when no Run ends.
const RETRY_EVERY: Duration = Duration::from_secs(30);

/// How long a Run waits with no live worker Run before its notice.
const NOTICE_AFTER: Duration = Duration::from_secs(10 * 60);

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
    /// The admitted Runs whose supervisor has not returned, by key.
    live: BTreeMap<String, Live>,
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
    /// queued then.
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
        let queued = Waiting {
            state,
            start,
            channels,
            estimate_mb,
            queued_at: registry::now()?,
            since: Instant::now(),
            wait: AdmissionWait::MaxRuns,
            noticed: false,
        };
        self.lock().waiting.push(queued);
        let reading = self.admit(hub).await;
        let wait = self
            .lock()
            .waiting
            .iter()
            .find(|waiting| waiting.start.run == run)
            .map(|waiting| waiting.wait);
        match (wait, reading) {
            (Some(AdmissionWait::Memory), Some(reading)) => Err(refusal(
                ErrorCode::RunAdmissionRefused,
                run.as_str(),
                MemoryShort {
                    available_mb: reading.available_mb,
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
            for (key, live) in &inner.live {
                repos
                    .entry(live.project.to_string())
                    .or_insert_with(|| (Arc::clone(&live.state), BTreeSet::new()))
                    .1
                    .insert(key.clone());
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
    /// could not be read, so no Run was decided.
    async fn admit(&self, hub: &Arc<Hub>) -> Option<AdmissionReading> {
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
        let decided = self.decide(&mut reading, held);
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

    /// Decides each waiting Run on `reading` under the lock, moving each
    /// admitted Run to the live ones and counting it into `reading`; while
    /// `held`, the budget interlock holds every one.
    fn decide(&self, reading: &mut AdmissionReading, held: bool) -> Decided {
        let mut inner = self.lock();
        let none_live = inner.live.is_empty();
        reading.live_runs = live_count(&inner);
        let mut taken_mb = 0;
        let mut decided = Decided::default();
        for mut waiting in std::mem::take(&mut inner.waiting) {
            let paused = self
                .logins
                .paused(waiting.start.route.provider, waiting.start.auth);
            let admitted = if paused {
                Err(AdmissionWait::LoginPaused)
            } else {
                admission::decide(reading, held, taken_mb, waiting.estimate_mb)
            };
            match admitted {
                Ok(()) => {
                    taken_mb += waiting.estimate_mb;
                    reading.live_runs += 1;
                    inner.live.insert(
                        waiting.start.run.as_str().to_owned(),
                        Live {
                            project: waiting.state.project().clone(),
                            state: Arc::clone(&waiting.state),
                            run: waiting.start.run.clone(),
                            task: waiting.start.task.clone(),
                            estimate_mb: waiting.estimate_mb,
                            queued_at: waiting.queued_at.clone(),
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
    /// notices whose counts changed.
    async fn reroute(&self, hub: &Hub) {
        let filings = {
            let mut inner = self.lock();
            let waiting = inner
                .waiting
                .iter_mut()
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

    /// Drops the ended Run `run` from the live ones and wakes the retry
    /// task.
    fn end(&self, run: &RunKey) {
        self.lock().live.remove(run.as_str());
        self.ended.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Asks admission again every [`RETRY_EVERY`] and at each Run's end, until
/// no Run waits.
async fn retry(hub: Arc<Hub>) {
    let scheduler = &hub.scheduler;
    let mut logins = scheduler.logins.subscribe();
    loop {
        tokio::select! {
            () = tokio::time::sleep(RETRY_EVERY) => {}
            () = scheduler.ended.notified() => {}
            _ = logins.changed() => {}
        }
        scheduler.admit(&hub).await;
        let mut inner = scheduler.lock();
        if inner.waiting.is_empty() {
            inner.retrying = false;
            return;
        }
    }
}

/// Starts the supervisor of the admitted Run `waiting` on its own task,
/// after clearing its notice, and ends its live entry once it returns.
fn launch(hub: &Arc<Hub>, waiting: Waiting) {
    let hub = Arc::clone(hub);
    tokio::spawn(async move {
        let Waiting {
            state,
            start,
            channels,
            noticed,
            ..
        } = waiting;
        let run = start.run.clone();
        let watch = crate::budget::watch(&hub, &state, run.clone());
        if noticed && let Err(error) = clear(&state, &run).await {
            tracing::error!(run = run.as_str(), %error, "the admission_waiting notice was not cleared");
        }
        supervise::supervise(Arc::clone(&hub), state, start, channels).await;
        watch.abort();
        hub.scheduler.end(&run);
    });
}

/// Clears the `admission_waiting` notice of `run`.
async fn clear(state: &RepoState, run: &RunKey) -> Result<(), String> {
    let subject = run_urn(state.project(), run).map_err(|error| error.to_string())?;
    let cleared = Notice {
        key: notice::key(Cause::AdmissionWaiting, Some(&subject)),
        code: Cause::AdmissionWaiting.as_str().to_owned(),
        text: format!("{run} started"),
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
fn run_urn(project: &ProjectCode, run: &RunKey) -> Result<Urn, UrnError> {
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Run(run.clone()),
    })
}

/// The number of live Runs; `hub.max_runs` bounds it far below `u32`.
fn live_count(inner: &Inner) -> u32 {
    u32::try_from(inner.live.len()).unwrap_or(u32::MAX)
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

/// A hub over one managed repository whose Runs launch the fake worker
/// with the jail off, and whose admission reads a memory the test sets.
#[cfg(test)]
pub(crate) mod testing {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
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

    /// The key of the fixture's Task number `number`, from 1.
    pub(crate) fn task(number: usize) -> String {
        format!("ABC-{number:04}")
    }

    pub(crate) struct Fixture {
        _root: TempDir,
        pub(crate) main: PathBuf,
        pub(crate) hub: Arc<Hub>,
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

            let operator = base.join("operator");
            let credentials = operator.join(".claude").join(".credentials.json");
            fs::create_dir_all(credentials.parent().ok_or("no parent")?)?;
            fs::write(&credentials, "{}")?;
            let instance = Instance::parse("test-admission")?;
            let identity = Identity::running(instance.clone(), home);
            let user = User {
                system: System::host(),
                env: [("EAWF_HOME", base.join("eawf"))]
                    .into_iter()
                    .collect::<Env>(),
                home: operator,
            };
            let mut workers = Workers::new(&identity, &user, HubEnv::new());
            fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
            fs::write(&workers.user_config, user_layer)?;
            workers.launcher = Launcher::Program(WorkerProgram {
                program: fake_worker()?.into_os_string(),
                args: vec![scenario.into()],
                folders: Vec::new(),
                contract: None,
            });
            workers.confinement = Confinement::Off;
            workers.certified = vec![Provider::Claude];
            adjust(&mut workers);
            let memory = Arc::new(AtomicU64::new(memory_mb));
            let reading = Arc::clone(&memory);
            let repos = Repos::new(Settings::new(WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance,
            }));
            let hub = Arc::new(Hub::new(HubParts {
                workers,
                scheduler: Scheduler::new(move || Ok(reading.load(Ordering::SeqCst) * MB)),
                ..HubParts::new(PeerIdentity::Uid(0), repos, RegistryTask::load(identity))
            }));
            let fixture = Self {
                _root: root,
                main,
                hub,
                memory_mb: memory,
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
                for line in fs::read_to_string(entry?.path())?.lines() {
                    let record: Value = serde_json::from_str(line)?;
                    if record["kind"] == kind {
                        records.push(record["data"].clone());
                    }
                }
            }
            Ok(records)
        }

        /// The worktree of the Task `task`.
        pub(crate) fn worktree(&self, task: &str) -> PathBuf {
            repo_at(&self.main).worktree(&task.to_lowercase())
        }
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
    fn fake_worker() -> Result<PathBuf, Box<dyn Error>> {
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
