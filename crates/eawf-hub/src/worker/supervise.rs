//! Supervising one worker Run from launch to its report.
//!
//! A dispatch prepares the Run's [`Start`] and hands it to [`supervise`],
//! which runs on its own task: it writes the Run's opening records,
//! creates the Run home and the Task worktree, starts the worker through
//! the jail launcher, reads the worker protocol from its standard output,
//! answers its requests, passes the controls of the Run on to it, and
//! writes the Run's ending once the worker is gone. The worker's output is
//! untrusted: every line is read by the protocol's closed model.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::DirBuilder;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use eawf_config::model::{ClaudeAuth, ClaudeDriver, Provider};
use eawf_git::worktree::{self, TaskWorktree};
use eawf_jail::Confinement;
use eawf_jail::activity::Activity;
use eawf_jail::credential::Credential;
use eawf_jail::env::HubEnv;
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_layout::{Env, Instance, User};
use eawf_model::error::DomainError;
#[cfg(target_os = "linux")]
use eawf_model::error::ErrorCode;
use eawf_model::keys::{BatchKey, Digest, ProjectCode, RunKey, TaskKey};
use eawf_model::run::{RunBinding, RunExitClass, WorktreeDisposition};
use eawf_model::runtime_ops::{RunControl, RunControlKind};
use eawf_model::status::RunStatus;
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Denied, GuardJudge, Hello, HubAnswer, HubControl,
    HubToWorker, Judgement, Refusal, RefusalTier, Reply, SteerPriority, WorkerToHub,
};
use eawf_store::log::NewRecord;
use eawf_store::record::{
    self, Body, Driver, ErrorSide, LoginAuth, RequestStamp, RunError, RunKind, RunLaunch, RunOpen,
    RunPhase, RunPhaseName, RunSession, RunStatusCause, RunStatusSet, Usage, UsageQuality,
    UsageSource, WorkerHello,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::index::is_terminal;
use crate::jail::commit::{GateJail, Reported};
#[cfg(target_os = "linux")]
use crate::jail::egress::{self, Egress};
use crate::jail::judge;
use crate::jail::record::{Decisions, REFUSAL_FILE};
use crate::jail::review::{NoReviewerRun, Reviewer, Reviews};
use crate::ops::stalls::{Fired, StallWatch};
use crate::registry::Identity;
use crate::repo_state::RepoState;
use crate::route::{Availability, Cause, Launch};
use crate::scheduler::queue::Scheduler;
use crate::server::Hub;
use crate::worker::exit::{self, After, Exit, Observed, OomWatch, Stop};
use crate::worker::sdk_folder::SdkMissing;
use crate::worker::{claude_sdk, cli, codex, login};

/// The folder of the hub home that holds one Run home per live Run.
const RUNS_DIR: &str = "runs";

/// The user configuration file's name in the instance's configuration
/// folder.
const USER_FILE: &str = "config.toml";

/// The actor of every record the supervisor writes.
const HUB_ACTOR: &str = "hub";

/// The lane of a Run's main agent in usage readings.
const MAIN_LANE: &str = "0";

/// The digest of an empty projection: worker Runs get no rules or memory
/// projection yet, so `run.launch` records zero bytes and this digest.
const EMPTY_DIGEST: &str =
    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The message a steer without text sends.
const NUDGE: &str = "Continue with the Task, then end with your report.";

/// How long a worker has to exit after its input closes, by a cancel or
/// after its report, before the hub kills it.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// How often the hub looks whether a worker whose output ended has exited.
const EXIT_POLL: Duration = Duration::from_millis(20);

/// How long a cancel waits for the Run to end before it answers with the
/// status the Run has then.
const CANCEL_WAIT: Duration = Duration::from_secs(30);

/// The socket the Run's egress proxy listens on, in the Run home.
#[cfg(target_os = "linux")]
const PROXY_SOCKET: &str = "proxy.sock";

/// The relay program's name, shipped beside the hub.
#[cfg(target_os = "linux")]
const RELAY: &str = "eawf-jail-relay";

/// The memory a worker Run's process tree may use: 4 GiB.
const MEMORY_MAX_BYTES: u64 = 4 << 30;

/// The process envelope of every worker Run: its memory and 1,024 tasks.
#[cfg(target_os = "linux")]
const LIMITS: eawf_jail::Limits = eawf_jail::Limits {
    memory_max_bytes: MEMORY_MAX_BYTES,
    tasks_max: 1024,
};

/// The code of the error a Run whose Batch is not known records instead of
/// the commit of its reported paths.
const COMMIT_UNBATCHED: &str = "commit_unbatched";

/// The turn limit of a salvage turn.
const SALVAGE_TURNS: u32 = 1;

/// A program a Run starts in its jail, which speaks the worker protocol on
/// its standard input and output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerProgram {
    /// The program.
    pub program: OsString,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// The folders the program reads from outside the workspace, visible
    /// read-only in the jail at their own paths.
    pub folders: Vec<PathBuf>,
    /// The Run contract the program reads as its first input line, for a
    /// worker that takes one.
    pub contract: Option<claude_sdk::Contract>,
}

/// A driver that cannot start a worker on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("driver_not_certified: the {driver} driver is not certified on this machine")]
pub struct DriverNotCertified {
    /// The driver's name.
    pub driver: &'static str,
}

/// Why a driver cannot start a worker of a route; the route then falls
/// back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotLaunchable {
    /// The driver is not certified on this machine.
    #[error(transparent)]
    Driver(#[from] DriverNotCertified),
    /// The Claude worker SDK is not installed for the bundled worker.
    #[error(transparent)]
    Sdk(#[from] SdkMissing),
    /// The jail shows a program's folders whole, after it hides the
    /// operator's home, so one that holds the home would show all of it.
    #[error(
        "driver_not_certified: the worker's program folder {} holds the operator's home, which its jail would show; move the program into a folder of its own",
        folder.display()
    )]
    HomeExposed {
        /// The program's folder.
        folder: PathBuf,
    },
}

/// What a Run's launch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launcher {
    /// The provider's driver: the Agent SDK worker or `claude -p` for
    /// Claude, as `providers.claude.driver` picks, and app-server for
    /// Codex.
    Drivers,
    /// One program for every Run, which speaks the worker protocol itself.
    /// Only tests construct it.
    Program(WorkerProgram),
}

/// The worker Runs of one hub: where their folders go, what they launch
/// with, and the control channel of each live Run.
#[derive(Debug)]
pub struct Workers {
    /// The hub's instance, which names each Run's scope.
    pub instance: Instance,
    /// `<hub home>/runs/`, the parent of every Run home.
    pub runs: PathBuf,
    /// The instance's user configuration file, the user layer of the
    /// routing and login settings.
    pub user_config: PathBuf,
    /// The operator's home folder: where the provider credential stores
    /// are found, and where the Run's private home is mounted.
    pub operator_home: PathBuf,
    /// The hub's own environment, read by name only.
    pub env: HubEnv,
    /// The providers whose drivers this hub builds. Whether a driver can
    /// start here is checked at each dispatch, so a runtime installed or
    /// certified while the hub runs is used by the next one.
    pub certified: Vec<Provider>,
    /// `<hub home>/certifications.json`: the Claude Code versions whose
    /// probe passed, which alone start `cli` Runs.
    pub certifications: PathBuf,
    /// What a launch starts.
    pub launcher: Launcher,
    /// How a Run's process is confined.
    pub confinement: Confinement,
    /// The bubblewrap program a jailed Run starts through; a dispatch
    /// checks it is installed.
    #[cfg(target_os = "linux")]
    pub bwrap: PathBuf,
    /// The relay a jailed Run starts first in its jail, which forwards the
    /// worker's connections to the Run's egress proxy; a jailed Run whose
    /// relay is not installed ends before its worker starts.
    #[cfg(target_os = "linux")]
    pub relay: PathBuf,
    /// Where the Claude worker on the Agent SDK is installed.
    pub claude_sdk: claude_sdk::Install,
    /// What starts the reviewer Run of a tier 2 request.
    pub reviewer: Arc<dyn Reviewer>,
    /// Held while the login question is looked for and opened, so two
    /// repositories that raise it together open one.
    pub(crate) raising_login: tokio::sync::Mutex<()>,
    /// The live Runs by key.
    live: Mutex<BTreeMap<String, LiveRun>>,
    /// The size of `live`, published at each change under its lock.
    live_count: watch::Sender<usize>,
}

/// The hub's side of one live Run.
#[derive(Debug)]
struct LiveRun {
    /// The repository the Run belongs to.
    project: ProjectCode,
    /// Where the controls of the Run go.
    controls: mpsc::UnboundedSender<Control>,
    /// The Run's status as the supervisor last wrote it.
    status: watch::Receiver<RunStatus>,
    /// The controls sent, by idempotency key, with their request digest.
    sent: BTreeMap<String, Digest>,
}

/// A control the supervisor passes to its worker.
#[derive(Debug)]
pub(crate) enum Control {
    /// A steer or an interrupt.
    Send(HubControl),
    /// A cancel, whose request the Run's ending record answers.
    Cancel(RequestStamp),
}

/// The channels a registered Run's supervisor is started with.
#[derive(Debug)]
pub(crate) struct Channels {
    controls: mpsc::UnboundedReceiver<Control>,
    status: watch::Sender<RunStatus>,
}

/// What a control request reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sent {
    /// The Run's status after the control: the ending status after a
    /// cancel, as soon as the Run ends.
    pub status: RunStatus,
    /// Whether an earlier request with the same key sent it.
    pub replayed: bool,
}

/// Why a control did not reach a Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSent {
    /// No live Run of this hub and repository has the key.
    NotLive,
    /// The key sent another control to the Run before.
    Conflict,
}

impl Workers {
    /// The workers of the hub `identity` names, for the operator `user`
    /// with the hub environment `env`: Run homes under the hub home, the
    /// user layer from the instance's configuration folder, every Run
    /// launched by its provider's driver inside the jail, the relay beside
    /// the running executable, the Claude worker installed for `user` and
    /// `env`, and both providers listed.
    #[must_use]
    pub fn new(identity: &Identity, user: &User, env: HubEnv) -> Self {
        Self {
            claude_sdk: claude_sdk::Install::new(user, &env),
            instance: identity.instance.clone(),
            runs: identity.hub_home.join(RUNS_DIR),
            user_config: user.roots(&identity.instance).config.join(USER_FILE),
            operator_home: user.home.clone(),
            env,
            certified: vec![Provider::Claude, Provider::Codex],
            certifications: identity.hub_home.join(cli::certify::FILE),
            launcher: Launcher::Drivers,
            confinement: Confinement::Jail,
            #[cfg(target_os = "linux")]
            bwrap: PathBuf::from(eawf_jail::linux::BWRAP),
            // With no executable named, the empty path is never a file, so
            // a jailed Run ends naming the missing relay.
            #[cfg(target_os = "linux")]
            relay: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|folder| folder.join(RELAY)))
                .unwrap_or_default(),
            reviewer: Arc::new(NoReviewerRun),
            raising_login: tokio::sync::Mutex::new(()),
            live: Mutex::new(BTreeMap::new()),
            live_count: watch::Sender::new(0),
        }
    }

    /// [`Workers::new`] for the operator this process runs as, with its
    /// environment. With no home folder known, the operator's home is
    /// empty, so a subscription login is found missing at launch.
    #[must_use]
    pub fn host(identity: &Identity) -> Self {
        let user = User {
            system: eawf_layout::System::host(),
            env: Env::from_process(),
            home: std::env::home_dir().unwrap_or_default(),
        };
        Self::new(identity, &user, std::env::vars_os().collect())
    }

    /// Returns what this machine can launch now.
    pub(crate) fn availability(&self) -> Availability {
        Availability {
            certified: self.certified.clone(),
            ..Availability::default()
        }
    }

    /// Registers the QUEUED Run `run` of the repository `project`, so its
    /// controls queue until its supervisor reads them.
    ///
    /// Returns the channels [`supervise`] takes.
    pub(crate) fn register(&self, run: RunKey, project: ProjectCode) -> Channels {
        let (send, controls) = mpsc::unbounded_channel();
        let (status, watched) = watch::channel(RunStatus::Queued);
        let mut live = self.lock();
        live.insert(
            run.as_str().to_owned(),
            LiveRun {
                project,
                controls: send,
                status: watched,
                sent: BTreeMap::new(),
            },
        );
        self.live_count.send_replace(live.len());
        Channels { controls, status }
    }

    /// Drops the entry of the Run `run`, whose ending is written.
    fn end(&self, run: &RunKey) {
        let mut live = self.lock();
        live.remove(run.as_str());
        self.live_count.send_replace(live.len());
    }

    /// Returns the number of live Runs, which changes as Runs register and
    /// end; the idle exit waits for it to be zero.
    pub(crate) fn live_runs(&self) -> watch::Receiver<usize> {
        self.live_count.subscribe()
    }

    /// Sends `control`, requested as `stamp`, to the live Run `run` of the
    /// repository `project`. A cancel answers once the Run has ended, or
    /// after [`CANCEL_WAIT`] with the status it has then.
    ///
    /// # Errors
    ///
    /// Returns [`NotSent::NotLive`] when no live Run of `project` has the
    /// key and [`NotSent::Conflict`] when the request's key sent another
    /// control to the Run.
    pub(crate) async fn control(
        &self,
        run: &RunKey,
        project: &ProjectCode,
        stamp: &RequestStamp,
        control: RunControl,
    ) -> Result<Sent, NotSent> {
        let cancel = control.kind() == RunControlKind::Cancel;
        let (mut status, replayed) = {
            let mut live = self.lock();
            let entry = live
                .get_mut(run.as_str())
                .filter(|entry| entry.project == *project)
                .ok_or(NotSent::NotLive)?;
            let replayed = match entry.sent.get(&stamp.idempotency_key) {
                Some(digest) if *digest == stamp.digest => true,
                Some(_) => return Err(NotSent::Conflict),
                None => false,
            };
            if !replayed {
                let message = match control {
                    RunControl::Steer { text } => Control::Send(HubControl::Steer {
                        priority: SteerPriority::Next,
                        text: text.unwrap_or_else(|| NUDGE.to_owned()),
                    }),
                    RunControl::Interrupt => Control::Send(HubControl::Interrupt {}),
                    RunControl::Cancel => Control::Cancel(stamp.clone()),
                };
                // The receiver lives until the supervisor removes this
                // entry, which it does under this lock.
                entry.controls.send(message).map_err(|_| NotSent::NotLive)?;
                entry
                    .sent
                    .insert(stamp.idempotency_key.clone(), stamp.digest.clone());
            }
            (entry.status.clone(), replayed)
        };
        if cancel {
            // A timeout answers the status the Run has then.
            let _ =
                tokio::time::timeout(CANCEL_WAIT, status.wait_for(|now| is_terminal(*now))).await;
        }
        let now = *status.borrow();
        Ok(Sent {
            status: now,
            replayed,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, LiveRun>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns the program that starts a worker of the route `route` with
/// `workers`' launcher: the jail's back end is checked first, a Claude
/// launch passes the login gate on `auth`, then the driver `driver` picks.
///
/// # Errors
///
/// Returns `jail_unavailable` when the jail cannot start, or the gate's
/// refusal, as `Err(Err(_))`; no Run opens and no process starts then. A
/// driver that cannot start a worker here comes as `Ok(Err(_))`, after
/// which the route falls back.
pub(crate) fn prepare(
    workers: &Workers,
    route: &Launch,
    auth: ClaudeAuth,
    driver: ClaudeDriver,
) -> Result<Result<WorkerProgram, NotLaunchable>, DomainError> {
    #[cfg(target_os = "linux")]
    crate::jail::backend_ready(workers.confinement, &workers.bwrap).map_err(|error| {
        DomainError {
            code: ErrorCode::JailUnavailable,
            message: error.to_string(),
            entity_ref: None,
            guard: None,
            remediation: "install your distribution's bubblewrap package, then dispatch again"
                .to_owned(),
        }
    })?;
    // `none` comes only with a Codex route: route resolution answers a
    // Claude route without a login first.
    let login = match auth {
        ClaudeAuth::Subscription => Some(LoginAuth::Subscription),
        ClaudeAuth::ApiKey => Some(LoginAuth::ApiKey),
        ClaudeAuth::None => None,
    };
    if route.provider == Provider::Claude
        && let Some(login) = login
    {
        login::gate(login, &workers.env)?;
    }
    let prepared = match &workers.launcher {
        Launcher::Drivers => match (route.provider, driver) {
            (Provider::Claude, ClaudeDriver::Sdk) => {
                claude_sdk::launch(&workers.claude_sdk, route).map_err(NotLaunchable::from)
            }
            (Provider::Claude, ClaudeDriver::Cli) => {
                cli::adapter::launch(&workers.env, &workers.certifications)
                    .map_err(NotLaunchable::from)
            }
            (Provider::Codex, ClaudeDriver::Sdk | ClaudeDriver::Cli) => {
                codex::session::launch(&workers.env).map_err(NotLaunchable::from)
            }
        },
        Launcher::Program(program) => Ok(program.clone()),
    };
    let exposed = prepared
        .as_ref()
        .ok()
        .and_then(|program| exposing(program, &workers.operator_home));
    let Some(folder) = exposed else {
        return Ok(prepared);
    };
    // The route may still fall back, and its answer then names no reason.
    let exposed = NotLaunchable::HomeExposed { folder };
    tracing::warn!(%exposed, "the driver starts no worker");
    Ok(Err(exposed))
}

/// Returns the first folder the jail would show for `program` that is
/// `home` or a folder above it, links resolved. The program's own folder
/// counts too: the `cli` driver names it only once the Run home exists.
fn exposing(program: &WorkerProgram, home: &Path) -> Option<PathBuf> {
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = resolved(home);
    let own = Path::new(&program.program);
    program
        .folders
        .iter()
        .map(PathBuf::as_path)
        .chain(own.parent().filter(|_| own.is_absolute()))
        .find(|folder| home.starts_with(resolved(folder)))
        .map(Path::to_path_buf)
}

/// Everything a dispatch resolved for one Run before its supervisor
/// starts.
#[derive(Debug)]
pub(crate) struct Start {
    /// The Run.
    pub run: RunKey,
    /// The Task it works for.
    pub task: TaskKey,
    /// The Batch the Task belongs to, named by the commit of its report;
    /// `None` while the Task's Batch is not known, which leaves the report
    /// uncommitted.
    pub batch: Option<BatchKey>,
    /// The Task's title, the subject of the commit of its report.
    pub title: String,
    /// The route it launches on.
    pub route: Launch,
    /// The selector that matched the route, which `run.launch` names.
    pub selector: eawf_config::model::Selector,
    /// The Claude driver; `None` for Codex.
    pub driver: Option<Driver>,
    /// The login kind of the route's provider.
    pub auth: LoginAuth,
    /// The activity of the Run's contract.
    pub activity: Activity,
    /// The effective `jail.profile`.
    pub profile: Profile,
    /// The provider credential the jail exposes.
    pub credential: Credential,
    /// The `origin` host and granted hosts of the Run's egress proxy.
    #[cfg(target_os = "linux")]
    pub egress: Egress,
    /// What the Run starts.
    pub program: WorkerProgram,
    /// The first message of a worker that takes a Run contract: the
    /// Task's title and intent.
    pub prompt: String,
    /// The tokens the Run may use before the hub stops it for its salvage
    /// turn; `None` means no cap.
    pub token_cap: Option<u64>,
    /// The provider session an interrupted Run resumes under its own key
    /// after a hub restart; `None` for a Run that starts new.
    pub resume: Option<String>,
    /// The Run this one dispatches once more, with how it ended, when
    /// recovery dispatches a Task again; `None` for a first dispatch.
    pub retry_of: Option<(RunKey, RunExitClass)>,
}

/// How a Run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ending {
    status: RunStatus,
    exit_class: Option<RunExitClass>,
    /// Whether a salvage turn produced the report.
    salvaged: bool,
    /// The cancel request the ending answers.
    request: Option<RequestStamp>,
    /// The error recorded before the ending, as its code and message.
    error: Option<(String, String)>,
    /// The worker's report, once one arrived.
    report: Option<AgentReport>,
}

impl Ending {
    /// A Run that failed before or at its launch, with the error `code`.
    fn refused(code: &str, message: String) -> Self {
        Self {
            status: RunStatus::Failed,
            exit_class: None,
            salvaged: false,
            request: None,
            error: Some((code.to_owned(), message)),
            report: None,
        }
    }
}

/// What a retry Run takes over from the Run it retries.
#[derive(Debug)]
struct Retry {
    /// The Run it retries.
    of: RunKey,
    /// How that Run ended.
    class: RunExitClass,
    /// The provider session it resumes; `None` starts a fresh one.
    session: Option<String>,
}

/// What a Run's last worker left for the Run that may follow.
#[derive(Debug, Clone, Default)]
struct Left {
    /// The provider session it recorded.
    session: Option<String>,
    /// The login its `hello` named.
    auth: Option<AuthSource>,
}

impl Left {
    /// The session a later turn may resume: one whose login is still the
    /// current login of `provider` in `state`'s repository.
    fn resumable(
        &self,
        workers: &Workers,
        state: &RepoState,
        provider: Provider,
    ) -> Option<String> {
        let auth = self.auth?;
        let current = exit::current_login(&workers.user_config, state.repo(), provider)?;
        self.session
            .clone()
            .filter(|_| exit::resumable(auth, current))
    }
}

/// The turn one worker process plays.
#[derive(Debug)]
struct Turn {
    /// The steer line sent right after the worker's `hello`.
    steer: Option<String>,
    /// The provider session id its Run contract names.
    session_id: String,
    /// Whether it is a salvage turn: tools off and no token cap.
    salvage: bool,
    /// Whether it resumes `session_id`, a session an earlier worker began.
    resume: bool,
    /// The provider session already recorded for the Run.
    session: Option<String>,
}

/// The folders of one Run home, `<hub home>/runs/<RUN>/`.
#[derive(Debug, Clone)]
struct RunFolders {
    /// The Run home.
    dir: PathBuf,
    /// The private home folder.
    home: PathBuf,
    /// The private temporary folder.
    tmp: PathBuf,
    /// The output folder, empty at launch.
    out: PathBuf,
    /// The toolchain cache.
    cache: PathBuf,
}

impl RunFolders {
    /// Creates the Run home of `run` under `runs`, readable by the hub's
    /// user only.
    fn create(runs: &Path, run: &RunKey) -> std::io::Result<Self> {
        let dir = runs.join(run.as_str());
        let folders = Self {
            home: dir.join("home"),
            tmp: dir.join("tmp"),
            out: dir.join("out"),
            cache: dir.join("cache"),
            dir,
        };
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        for folder in [&folders.home, &folders.tmp, &folders.out, &folders.cache] {
            builder.create(folder)?;
        }
        Ok(folders)
    }
}

/// Writes the Run's records in order through its repository's writer.
struct Recorder<'a> {
    state: &'a RepoState,
    run: &'a RunKey,
}

impl Recorder<'_> {
    /// Writes `body` and waits for its acknowledgement. A store failure is
    /// logged: the Run goes on, as its worker cannot be told.
    async fn write(&self, body: Body) {
        let written = match self.state.submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body,
        }) {
            Ok(acknowledgement) => acknowledgement.await.map(drop),
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            tracing::error!(run = self.run.as_str(), %error, "a Run record was not written");
        }
    }

    /// Writes the Run's move to `status` under the repository's mutation
    /// guard, so no transition decides on the status it replaces.
    async fn status(&self, status: RunStatus, ending: Option<&Ending>) {
        let _alone = self.state.mutating().await;
        let mut set = RunStatusSet::moved(
            self.run.clone(),
            status,
            ending.and_then(|ending| ending.request.clone()),
        );
        set.exit_class = ending.and_then(|ending| ending.exit_class);
        set.salvaged = ending.is_some_and(|ending| ending.salvaged);
        self.write(Body::RunStatus(set)).await;
    }

    async fn phase(&self, phase: RunPhaseName, hello: Option<WorkerHello>) {
        self.write(Body::RunPhase(RunPhase {
            run: self.run.clone(),
            phase,
            hello,
        }))
        .await;
    }

    async fn error(&self, code: String, message: String) {
        self.write(Body::RunError(RunError {
            run: self.run.clone(),
            code,
            class: ErrorSide::Hub,
            message,
            diagnostic_ref: None,
        }))
        .await;
    }
}

/// Supervises the Run `start` describes, of the repository `state`, from
/// its opening records until its worker is gone, then removes its Run
/// home, writes its ending and drops its entry in `hub`'s workers.
/// `channels` are those [`Workers::register`] gave for the Run.
///
/// An infrastructure ending is retried once as a new Run, supervised
/// here in turn; a retry that ends on infrastructure too files one notice
/// in place of a second retry.
pub(crate) async fn supervise(
    hub: Arc<Hub>,
    state: Arc<RepoState>,
    mut start: Start,
    mut channels: Channels,
) {
    let mut retry: Option<Retry> = start.retry_of.take().map(|(of, class)| Retry {
        of,
        class,
        session: None,
    });
    loop {
        let (class, left) = supervise_run(&hub, &state, &start, retry.as_ref(), channels).await;
        let ended = start.run.clone();
        match exit::after(class, retry.as_ref().map(|retry| (&retry.of, retry.class))) {
            After::Done => return,
            After::GiveUp { first, second } => {
                if let Err(error) = exit::give_up(
                    &state,
                    &start.task,
                    &first,
                    (&ended, second),
                    MEMORY_MAX_BYTES,
                )
                .await
                {
                    tracing::error!(run = ended.as_str(), %error, "the dispatch failure notice was not filed");
                }
                return;
            }
            After::Retry(class) => {
                crate::scheduler::login::before_retry(&hub, &state, &start, class).await;
                let run = match exit::open_retry(&state, &start.task, &ended).await {
                    Ok(run) => run,
                    Err(error) => {
                        tracing::error!(run = ended.as_str(), %error, "the retry Run was not written");
                        return;
                    }
                };
                channels = hub.workers.register(run.clone(), state.project().clone());
                retry = Some(Retry {
                    of: ended,
                    class,
                    session: left.resumable(&hub.workers, &state, start.route.provider),
                });
                start.run = run;
            }
        }
    }
}

/// Supervises one Run of `start`, the retry `retry` describes when it is
/// one, with the `channels` of its registration.
///
/// Returns the Run's exit class and what its last worker left.
async fn supervise_run(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    start: &Start,
    retry: Option<&Retry>,
    channels: Channels,
) -> (Option<RunExitClass>, Left) {
    let Channels {
        mut controls,
        status,
    } = channels;
    let recorder = Recorder {
        state,
        run: &start.run,
    };
    let folders = RunFolders::create(&hub.workers.runs, &start.run);
    let session = start
        .resume
        .clone()
        .or_else(|| retry.and_then(|retry| retry.session.clone()))
        .unwrap_or_else(session_id);
    let (ending, left) = match open(&recorder, start, retry, &session).await {
        Err(reason) => (Ending::refused("jail_unavailable", reason), Left::default()),
        Ok(launch) => {
            status.send_replace(RunStatus::Running);
            match &folders {
                Err(error) => (
                    Ending::refused(
                        "run_home_unavailable",
                        format!("cannot create the Run home: {error}"),
                    ),
                    Left::default(),
                ),
                Ok(folders) => {
                    let decisions = Arc::new(Decisions::new(
                        start.run.clone(),
                        store_activity(start.activity),
                        launch.policy_digest.clone(),
                        Arc::clone(state),
                        folders.tmp.join(REFUSAL_FILE),
                    ));
                    let reviews = Reviews::new(
                        Arc::clone(hub),
                        Arc::clone(state),
                        (start.run.clone(), start.task.clone()),
                        start.profile,
                        Arc::clone(&hub.workers.reviewer),
                    );
                    let run = RunContext {
                        workers: &hub.workers,
                        state,
                        recorder: &recorder,
                        start,
                        folders,
                        decisions: &decisions,
                        scheduler: &hub.scheduler,
                        reviews: &reviews,
                    };
                    proxied(&run, launch, retry, &session, &mut controls).await
                }
            }
        }
    };
    // The worker is gone, so its home goes before the ending is written: a
    // reader that sees the ending sees no Run home.
    if let Ok(folders) = folders
        && let Err(error) = tokio::fs::remove_dir_all(&folders.dir).await
    {
        tracing::warn!(run = start.run.as_str(), %error, "the Run home was not removed");
    }
    if let Some((code, message)) = ending.error.clone() {
        recorder.error(code, message).await;
    }
    recorder.status(ending.status, Some(&ending)).await;
    status.send_replace(ending.status);
    hub.workers.end(&start.run);
    (ending.exit_class, left)
}

/// Writes `run.open` with the provider session id `session`, `run.launch`
/// and the move to RUNNING with phase `admitted`. A retry Run names the
/// Run it retries; a resumed Run opened before, so it writes no
/// `run.open`, and its move to RUNNING names the resume and keeps the
/// worktree.
///
/// Returns the `run.launch` record written.
///
/// # Errors
///
/// Returns why a Run's jail policy or projection has no digest; nothing
/// is written then.
async fn open(
    recorder: &Recorder<'_>,
    start: &Start,
    retry: Option<&Retry>,
    session: &str,
) -> Result<RunLaunch, String> {
    let binding = RunBinding::Task(start.task.clone());
    let policy = JailPolicy::compile(start.profile, start.activity, &binding)
        .digest()
        .map_err(|error| error.to_string())?;
    let empty = Digest::try_from(EMPTY_DIGEST.to_owned()).map_err(|error| error.to_string())?;
    let provider = store_provider(start.route.provider);
    if start.resume.is_none() {
        recorder
            .write(Body::RunOpen(Box::new(RunOpen {
                run: start.run.clone(),
                kind: RunKind::Worker,
                provider,
                harness: None,
                session_ref: session.to_owned(),
                task_key: Some(start.task.clone()),
                job_key: None,
                parent_run: None,
                retry_of: retry.map(|retry| retry.of.clone()),
                activity: store_activity(start.activity),
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })))
            .await;
    }
    let launch = RunLaunch {
        run: start.run.clone(),
        selector: start.selector.to_string(),
        provider,
        driver: start.driver,
        model: start.route.model.clone(),
        effort_requested: start.route.effort_requested.clone(),
        max_turns: start
            .route
            .max_turns
            .and_then(|turns| u32::try_from(turns.get()).ok()),
        fallback: start.route.fallback.map(store_fallback),
        auth: start.auth,
        rules_digest: empty.clone(),
        rules_bytes: 0,
        memory_ids: Vec::new(),
        memory_digest: empty,
        memory_bytes: 0,
        policy_digest: policy,
    };
    recorder.write(Body::RunLaunch(launch.clone())).await;
    if start.resume.is_some() {
        let _alone = recorder.state.mutating().await;
        let mut set = RunStatusSet::moved(start.run.clone(), RunStatus::Running, None);
        set.cause = Some(RunStatusCause::Resume);
        set.worktree_disposition = Some(WorktreeDisposition::Keep);
        recorder.write(Body::RunStatus(set)).await;
    } else {
        recorder.status(RunStatus::Running, None).await;
    }
    recorder.phase(RunPhaseName::Admitted, None).await;
    Ok(launch)
}

/// What every worker process of one Run shares.
struct RunContext<'a> {
    workers: &'a Workers,
    state: &'a Arc<RepoState>,
    scheduler: &'a Scheduler,
    recorder: &'a Recorder<'a>,
    start: &'a Start,
    folders: &'a RunFolders,
    /// The Run's boundary decisions, across its salvage turn too.
    decisions: &'a Arc<Decisions>,
    /// The Run's reviews and their verdict cache.
    reviews: &'a Reviews,
}

/// Serves the egress proxy of `run` at its Run home while [`work`] runs
/// the Run, and stops it once the Run's last process is gone, before the
/// Run home goes.
///
/// Returns the Run's ending and what its last worker left; a proxy that
/// cannot listen ends the Run `jail_unavailable` before anything starts.
#[cfg(target_os = "linux")]
async fn proxied(
    run: &RunContext<'_>,
    launch: RunLaunch,
    retry: Option<&Retry>,
    session_id: &str,
    controls: &mut mpsc::UnboundedReceiver<Control>,
) -> (Ending, Left) {
    let start = run.start;
    let socket = run.folders.dir.join(PROXY_SOCKET);
    let policy = JailPolicy::compile(
        start.profile,
        start.activity,
        &RunBinding::Task(start.task.clone()),
    );
    let provider = match start.route.provider {
        Provider::Claude => eawf_jail::provider::Provider::Claude,
        Provider::Codex => eawf_jail::provider::Provider::Codex,
    };
    let decisions = Arc::clone(run.decisions);
    let proxy = match egress::serve(&socket, &policy, provider, &start.egress, decisions) {
        Ok(proxy) => proxy,
        Err(error) => {
            let message = format!(
                "jail_unavailable: the egress proxy cannot listen on {}: {error}",
                socket.display()
            );
            return (
                Ending::refused("jail_unavailable", message),
                Left::default(),
            );
        }
    };
    let worked = work(run, launch, retry, session_id, controls).await;
    proxy.stop();
    worked
}

/// Runs the Run with [`work`]: off Linux no egress proxy is served, as
/// the launcher refuses every Run while its back end is not built.
#[cfg(not(target_os = "linux"))]
async fn proxied(
    run: &RunContext<'_>,
    launch: RunLaunch,
    retry: Option<&Retry>,
    session_id: &str,
    controls: &mut mpsc::UnboundedReceiver<Control>,
) -> (Ending, Left) {
    work(run, launch, retry, session_id, controls).await
}

/// Makes the Run's worktree, starts its worker with the provider session
/// id `session_id` and reads it to its end; a cap ending whose session may
/// resume gets one salvage turn, recorded as a second launch of `launch`
/// with one turn. A retry Run that resumes its session starts with the
/// steer line naming how `retry` ended.
///
/// Returns the Run's ending and what its last worker left.
async fn work(
    run: &RunContext<'_>,
    launch: RunLaunch,
    retry: Option<&Retry>,
    session_id: &str,
    controls: &mut mpsc::UnboundedReceiver<Control>,
) -> (Ending, Left) {
    let main = run.state.repo().main_root.clone();
    let path = run
        .state
        .repo()
        .worktree(&run.start.task.as_str().to_lowercase());
    let task = run.start.task.clone();
    let made = {
        let main = main.clone();
        tokio::task::spawn_blocking(move || worktree::ensure(&main, &path, &task)).await
    };
    let tree = match made {
        Ok(Ok(tree)) => tree,
        Ok(Err(error)) => {
            return (
                Ending::refused("worktree_unavailable", error.to_string()),
                Left::default(),
            );
        }
        Err(error) => {
            return (
                Ending::refused("worktree_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    let first = Turn {
        steer: match &run.start.resume {
            Some(_) => Some(crate::recovery::RESUME_STEER.to_owned()),
            None => retry.and_then(|retry| {
                retry
                    .session
                    .as_ref()
                    .map(|_| exit::resume_steer(retry.class))
            }),
        },
        salvage: false,
        resume: retry.is_some_and(|retry| retry.session.is_some()),
        session_id: session_id.to_owned(),
        session: run.start.resume.clone(),
    };
    let (ending, left) = attempt(run, &main, &tree, first, controls).await;
    let session = left.resumable(run.workers, run.state, run.start.route.provider);
    let Some((cap, session)) = ending
        .exit_class
        .zip(session)
        .filter(|&(class, _)| exit::salvages(Some(class), true))
    else {
        commit(run, &main, &tree, &ending).await;
        return (ending, left);
    };
    // The Run's ending carries the salvage turn's error, so the capped
    // turn's goes first.
    if let Some((code, message)) = ending.error {
        run.recorder.error(code, message).await;
    }
    run.recorder
        .write(Body::RunLaunch(RunLaunch {
            max_turns: Some(SALVAGE_TURNS),
            ..launch
        }))
        .await;
    let salvage = Turn {
        steer: Some(exit::SALVAGE_MESSAGE.to_owned()),
        salvage: true,
        resume: true,
        session_id: session.clone(),
        session: Some(session),
    };
    let (turn, left) = attempt(run, &main, &tree, salvage, controls).await;
    let settled = exit::settle_salvage(cap, turn.exit_class);
    let ending = Ending {
        status: settled.status,
        exit_class: settled.exit_class,
        salvaged: settled.salvaged,
        ..turn
    };
    commit(run, &main, &tree, &ending).await;
    (ending, left)
}

/// Commits the paths the report of a Run that ended COMPLETED lists, in
/// its Task worktree `tree` of the main checkout `main`, after the
/// repository's pre-commit hook passed in the Run's gate jail. A Run whose
/// report lists no path gets no commit. A refused commit, or one of a Run
/// whose Batch is not known, is recorded on the Run as a `run.error` with
/// its code, and the Run stays COMPLETED.
async fn commit(run: &RunContext<'_>, main: &Path, tree: &TaskWorktree, ending: &Ending) {
    let Some(report) = ending
        .report
        .as_ref()
        .filter(|report| ending.status == RunStatus::Completed && !report.changed_paths.is_empty())
    else {
        return;
    };
    let start = run.start;
    let Some(batch) = start.batch.clone() else {
        run.recorder
            .error(
                COMMIT_UNBATCHED.to_owned(),
                format!(
                    "{COMMIT_UNBATCHED}: {} names no Batch, so its reported paths stay uncommitted",
                    start.task
                ),
            )
            .await;
        return;
    };
    let reported = Reported {
        batch,
        task: start.task.clone(),
        run: start.run.clone(),
        main: main.to_path_buf(),
        tree: tree.clone(),
        paths: report.changed_paths.clone(),
        message: format!("{}\n\n{}", start.title, report.summary),
    };
    let gate = gate_jail(run.workers, main, run.folders, tree, start);
    if let Err(error) = crate::jail::commit::commit_reported(run.state, reported, gate).await {
        run.recorder
            .error(error.code().to_owned(), error.to_string())
            .await;
    }
}

/// Starts one worker process of `run` in the worktree `tree` of the main
/// checkout `main` and reads it, playing `turn`, until it is gone.
///
/// Returns how the attempt ended and what the worker left.
async fn attempt(
    run: &RunContext<'_>,
    main: &Path,
    tree: &TaskWorktree,
    turn: Turn,
    controls: &mut mpsc::UnboundedReceiver<Control>,
) -> (Ending, Left) {
    let start = run.start;
    let contract = match &start.program.contract {
        None => None,
        Some(contract) => match contract.line(&start.prompt, &tree.path, &turn.session_id) {
            Ok(line) => Some(line),
            Err(error) => {
                return (
                    Ending::refused(
                        "run_contract_invalid",
                        format!("the Run contract cannot be written: {error}"),
                    ),
                    Left::default(),
                );
            }
        },
    };
    if start.route.provider == Provider::Codex
        && let Err(error) = codex::session::write_home(&run.folders.home)
    {
        return (
            Ending::refused(
                "run_home_unavailable",
                format!("cannot write the private Codex home: {error}"),
            ),
            Left::default(),
        );
    }
    // claude -p names the Run settings file and the provider session on
    // its command line, so its command is built once the Run home exists.
    let cli = match start.driver {
        Some(Driver::Cli) => {
            let (program, home) = (&start.program.program, &run.folders.home);
            let session_id = &turn.session_id;
            let env = &run.workers.env;
            let seen =
                cli::adapter::seen_home(run.workers.confinement, home, &run.workers.operator_home);
            let kind = match (turn.salvage, turn.resume) {
                (true, _) => cli::argv::TurnKind::Salvage,
                (false, true) => cli::argv::TurnKind::Resumed,
                (false, false) => cli::argv::TurnKind::Fresh,
            };
            match cli::adapter::command(program, &start.route, home, seen, session_id, kind, env)
                .await
            {
                Ok(launch) => Some(launch),
                Err(error) => {
                    let refused = Ending::refused(error.code(), error.to_string());
                    return (refused, Left::default());
                }
            }
        }
        Some(Driver::Sdk) | None => None,
    };
    let program = cli
        .as_ref()
        .map_or(&start.program, |launch| &launch.program);
    let mut child = match start_process(run.workers, main, run.folders, tree, start, program) {
        Ok(child) => child,
        Err(error) => {
            return (
                Ending::refused("jail_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    run.recorder.phase(RunPhaseName::Spawned, None).await;
    let streams = (child.stdin.take(), child.stdout.take());
    let (Some(stdin), Some(stdout)) = streams else {
        kill(&mut child).await;
        return (
            Ending::refused(
                "jail_unavailable",
                "the worker's standard streams are not piped".to_owned(),
            ),
            Left::default(),
        );
    };
    let (stdin, stdout) = match (ChildStdin::from_std(stdin), ChildStdout::from_std(stdout)) {
        (Ok(stdin), Ok(stdout)) => (stdin, stdout),
        (Err(error), _) | (_, Err(error)) => {
            kill(&mut child).await;
            return (
                Ending::refused("jail_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    // The Codex app-server speaks JSON-RPC, so its session speaks the
    // worker protocol in its place.
    let (stdin, stdout): (WorkerInput, WorkerOutput) = match start.route.provider {
        Provider::Claude => match cli {
            None => (Box::new(stdin), Box::new(stdout)),
            // claude -p speaks stream-json, so its session speaks the
            // worker protocol in its place.
            Some(launch) => {
                let cli_run = cli::adapter::CliRun {
                    login: launch.login,
                    effort: start.route.effort.clone(),
                    prompt: start.prompt.clone(),
                    pid: child.id(),
                    run: start.run.clone(),
                    cwd: tree.path.clone(),
                    // The Linux jail shows the Run home at the operator's
                    // home and the Run's temporary folder at /tmp.
                    home: run.workers.operator_home.clone(),
                    tmp: PathBuf::from("/tmp"),
                };
                let (output, input) = cli::adapter::attach(cli_run, stdout, stdin);
                (Box::new(input), Box::new(output))
            }
        },
        Provider::Codex => {
            let codex_run = codex::session::CodexRun {
                run: start.run.clone(),
                model: start.route.model.clone(),
                effort: start.route.effort.clone(),
                cwd: tree.path.clone(),
                prompt: start.prompt.clone(),
                developer_instructions: String::new(),
            };
            let (output, input) = codex::session::attach(codex_run, stdout, stdin);
            (Box::new(input), Box::new(output))
        }
    };
    let mut session = Session {
        recorder: run.recorder,
        decisions: run.decisions,
        reviews: run.reviews,
        profile: start.profile,
        auth: start.auth,
        provider: start.route.provider,
        stdin: Some(stdin),
        hello: None,
        provider_session: turn.session,
        first_event_seen: false,
        report: None,
        cancel: None,
        stop: None,
        error: None,
        observed: Observed::default(),
        token_cap: start.token_cap.filter(|_| !turn.salvage),
        salvage: turn.salvage,
        steer: turn.steer,
        oom: None,
        state: run.state,
        scheduler: run.scheduler,
        stall: StallWatch::new(
            &run.scheduler.stalls,
            &run.workers.user_config,
            start,
            run.state.project(),
        ),
    };
    if let Some(line) = contract {
        session.write_line(&line).await;
    }
    session.read(stdout, controls, &mut child).await;
    let exited = wait(&mut child).await;
    session.ending(exited)
}

/// Starts `program`, the worker program of `start`, in its jail on Linux,
/// working in the Task worktree `tree` of the main checkout `main`.
#[cfg(target_os = "linux")]
fn start_process(
    workers: &Workers,
    main: &Path,
    folders: &RunFolders,
    tree: &TaskWorktree,
    start: &Start,
    program: &WorkerProgram,
) -> Result<Child, eawf_jail::LaunchError> {
    let relay = if workers.confinement == Confinement::Jail {
        crate::jail::relay_ready(&workers.relay)?;
        Some(workers.relay.clone())
    } else {
        None
    };
    let jail = run_jail(workers, main, folders, tree, start, program, relay);
    eawf_jail::launch(
        &jail,
        &workers.env,
        &program.program,
        &program.args,
        workers.confinement,
    )
}

/// Returns the jail of one process of the Run `start`, working in the
/// Task worktree `tree` of the main checkout `main` with the toolchain
/// folders of `program`, in a transient scope of its own, started through
/// `relay` when it is one.
#[cfg(target_os = "linux")]
fn run_jail(
    workers: &Workers,
    main: &Path,
    folders: &RunFolders,
    tree: &TaskWorktree,
    start: &Start,
    program: &WorkerProgram,
    relay: Option<PathBuf>,
) -> eawf_jail::RunJail {
    eawf_jail::RunJail {
        run: start.run.clone(),
        operator_home: workers.operator_home.clone(),
        run_home: folders.home.clone(),
        run_tmp: folders.tmp.clone(),
        proxy_socket: folders.dir.join(PROXY_SOCKET),
        relay,
        main_checkout: main.to_path_buf(),
        workspace: eawf_jail::Workspace::Worktree {
            path: tree.path.clone(),
            git_admin: tree.git_dir.clone(),
        },
        toolchain_dirs: program.folders.clone(),
        toolchain_cache: folders.cache.clone(),
        credential: start.credential.clone(),
        limits: LIMITS,
        scope: eawf_jail::scope_unit(&workers.instance, &start.run, launch_stamp()),
    }
}

/// Returns the gate jail the pre-commit hook of the Run `start` runs in:
/// the Run's own jail over its Task worktree `tree`, in a scope of its own,
/// with no relay, as a gate's own egress is not served.
#[cfg(target_os = "linux")]
fn gate_jail(
    workers: &Workers,
    main: &Path,
    folders: &RunFolders,
    tree: &TaskWorktree,
    start: &Start,
) -> GateJail {
    GateJail {
        jail: run_jail(workers, main, folders, tree, start, &start.program, None),
        hub: workers.env.clone(),
        confinement: workers.confinement,
    }
}

/// Returns the gate jail off Linux, where the jail launcher refuses every
/// hook run while its back end is not built.
#[cfg(not(target_os = "linux"))]
fn gate_jail(
    _workers: &Workers,
    _main: &Path,
    _folders: &RunFolders,
    _tree: &TaskWorktree,
    _start: &Start,
) -> GateJail {
    GateJail {}
}

/// The nanoseconds since 1970, which tell one Run's scopes apart.
#[cfg(target_os = "linux")]
fn launch_stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// Starts `program`, the worker program of a Run, in its jail off Linux,
/// whose launcher refuses every Run while its back end is not built. A
/// test build with `Confinement::Off` starts it with no jail in the Task
/// worktree `tree`, so the hub's scheduling tests get a live worker; a
/// release build has no such path.
#[cfg(not(target_os = "linux"))]
fn start_process(
    #[cfg_attr(
        not(test),
        expect(unused_variables, reason = "only a test build turns the jail off")
    )]
    workers: &Workers,
    _main: &Path,
    _folders: &RunFolders,
    #[cfg_attr(
        not(test),
        expect(unused_variables, reason = "only a test build turns the jail off")
    )]
    tree: &TaskWorktree,
    _start: &Start,
    program: &WorkerProgram,
) -> Result<Child, eawf_jail::LaunchError> {
    let mut command = eawf_layout::process::command(&program.program);
    command.args(&program.args);
    #[cfg(test)]
    if workers.confinement != Confinement::Jail {
        use std::process::Stdio;
        return command
            .current_dir(&tree.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| eawf_jail::LaunchError::JailUnavailable {
                backend: eawf_jail::Backend::for_host(),
                reason: format!(
                    "cannot start {}: {error}",
                    command.get_program().to_string_lossy()
                ),
            });
    }
    eawf_jail::launch(&command)
}

/// The input a worker reads the hub's lines from.
type WorkerInput = Box<dyn AsyncWrite + Send + Unpin>;

/// The output the hub reads a worker's protocol from.
type WorkerOutput = Box<dyn AsyncRead + Send + Unpin>;

/// The hub's reading of one worker's protocol.
struct Session<'a, 'r> {
    recorder: &'a Recorder<'r>,
    /// The Run's boundary decisions.
    decisions: &'a Decisions,
    /// The Run's reviews.
    reviews: &'a Reviews,
    /// The effective `jail.profile` the Run's requests are judged under.
    profile: Profile,
    /// The login the Run's provider is configured with.
    auth: LoginAuth,
    provider: Provider,
    /// The worker's input; `None` once closed.
    stdin: Option<WorkerInput>,
    hello: Option<Hello>,
    /// The provider session recorded for the Run, once one is.
    provider_session: Option<String>,
    first_event_seen: bool,
    /// The report, once one arrived.
    report: Option<AgentReport>,
    /// The cancel request sent, once one is.
    cancel: Option<RequestStamp>,
    /// Why the hub stopped the worker, which kills it.
    stop: Option<Stop>,
    /// The error recorded before the ending, as its code and message.
    error: Option<(String, String)>,
    /// What the provider messages say about the ending.
    observed: Observed,
    /// The token cap this worker is stopped at.
    token_cap: Option<u64>,
    /// Whether this is a salvage turn, whose tool calls are all refused.
    salvage: bool,
    /// The steer line sent after the `hello`, until it is sent.
    steer: Option<String>,
    /// The watch on the worker's out-of-memory kills, from its `hello`.
    oom: Option<OomWatch>,
    /// The Run's repository, where a login pause is recorded.
    state: &'a Arc<RepoState>,
    /// The admission queue, with the login pauses and the stalls.
    scheduler: &'a Scheduler,
    /// The stall clock of this worker.
    stall: StallWatch<'a>,
}

impl Session<'_, '_> {
    /// Reads `stdout` and passes `controls` on until the worker's output
    /// ends or the hub stops the worker, killing `child` when it outlives
    /// a closed input by [`EXIT_GRACE`].
    async fn read(
        &mut self,
        stdout: impl AsyncRead + Unpin,
        controls: &mut mpsc::UnboundedReceiver<Control>,
        child: &mut Child,
    ) {
        let mut lines = BufReader::new(stdout).lines();
        let mut kill_at: Option<Instant> = None;
        let mut controls_open = true;
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    self.stall.heard();
                    let greeted = self.hello.is_some();
                    self.line(&line).await;
                    if !greeted && self.hello.is_some() {
                        // The worker runs in its own scope by its hello.
                        self.oom = OomWatch::start(child.id());
                    }
                    if self.stop.is_some() {
                        kill(child).await;
                        break;
                    }
                    if self.report.is_some() && self.stdin.take().is_some() {
                        kill_at = Some(Instant::now() + EXIT_GRACE);
                    }
                }
                control = controls.recv(), if controls_open && self.stdin.is_some() => {
                    match control {
                        Some(Control::Send(message)) => {
                            self.send(&HubToWorker::Control(message)).await;
                        }
                        Some(Control::Cancel(stamp)) => {
                            self.send(&HubToWorker::Control(HubControl::Cancel {})).await;
                            self.stdin = None;
                            self.cancel = Some(stamp);
                            kill_at = Some(Instant::now() + EXIT_GRACE);
                        }
                        None => controls_open = false,
                    }
                }
                () = sleep_until(kill_at), if kill_at.is_some() => {
                    kill(child).await;
                    kill_at = None;
                }
                () = tokio::time::sleep_until(self.stall.due()), if self.stdin.is_some() => {
                    if self.stalled(child).await {
                        break;
                    }
                }
            }
        }
    }

    /// Acts on the worker's stall: sends its one steer, or kills it at its
    /// wall time. A Run whose login is rate-limited is killed with no stop,
    /// so it ends by the rate limit it observed and is retried after the
    /// pause; any other is stopped as cancelled.
    ///
    /// Returns whether the worker was killed.
    async fn stalled(&mut self, child: &mut Child) -> bool {
        let logins = &self.scheduler.logins;
        let until = logins.rate_limited_until(self.provider, self.auth);
        match self.stall.fire(self.recorder.state, until).await {
            Fired::Steer(text) => {
                let steer = HubControl::Steer {
                    priority: SteerPriority::Next,
                    text,
                };
                self.send(&HubToWorker::Control(steer)).await;
                false
            }
            Fired::Cancel => {
                if until.is_none() {
                    let message = "stall_wall_time: the Run sent no event until its wall time";
                    self.stopped(Stop::Cancelled, "stall_wall_time", message.to_owned());
                }
                kill(child).await;
                true
            }
        }
    }

    /// Handles one line of the worker's output.
    async fn line(&mut self, line: &str) {
        let message = match WorkerToHub::parse(line) {
            Ok(message) => message,
            Err(violation) => return self.violation(violation.detail),
        };
        let hello_first = matches!(message, WorkerToHub::Hello(_)) == self.hello.is_none();
        if !hello_first {
            return self.violation("hello must come first and only once".to_owned());
        }
        match message {
            WorkerToHub::Hello(hello) => self.hello(hello).await,
            WorkerToHub::Event(event) => self.event(&event.payload).await,
            WorkerToHub::GuardJudge(request) => self.judge(&request).await,
            WorkerToHub::ToolCall(call) => {
                let refusal = if self.salvage {
                    exit::tools_off(&call.operation)
                } else {
                    Refusal {
                        denied: Denied,
                        rule_id: "guard.unjudged".to_owned(),
                        tier: RefusalTier::Rule,
                        reason: format!(
                            "the hub serves no eawf tool to worker Runs yet, so {} is closed",
                            call.operation
                        ),
                        remedy: "do the work without the tool, then list it in your report"
                            .to_owned(),
                    }
                };
                self.send(&HubToWorker::Answer(HubAnswer {
                    answer: call.id,
                    reply: Reply::Refusal(refusal),
                }))
                .await;
            }
            WorkerToHub::Report(message) => {
                self.recorder
                    .write(Body::RunReport(Box::new(record::RunReport {
                        run: self.recorder.run.clone(),
                        report: message.report.clone(),
                    })))
                    .await;
                self.report = Some(message.report);
            }
        }
    }

    /// Judges the worker's `request` under the Run's profile, records the
    /// decision and answers it; a call sent to review gets `review`, then
    /// the review's decision under the same id, and a salvage turn refuses
    /// every call. Each decision is recorded before the worker reads it;
    /// the review that reaches the reviewer's denial limit stops the Run.
    async fn judge(&mut self, request: &GuardJudge) {
        let answer = if self.salvage {
            judge::Answer::Ruled(Judgement::Deny {
                refusal: exit::tools_off(&request.tool),
            })
        } else {
            judge::answer(request, self.profile)
        };
        let first = answer.judgement();
        self.decisions.judged(request, &first).await;
        self.judgement(request.id, first).await;
        if let judge::Answer::Review { rule, tier } = answer {
            let reviewed = self
                .reviews
                .request(self.decisions, request, rule, tier)
                .await;
            self.judgement(request.id, reviewed.judgement).await;
            if reviewed.blocked {
                self.stopped(
                    Stop::Cancelled,
                    "reviewer_denial_limit",
                    format!(
                        "reviewer_denial_limit: the reviewer refused {} too often; the Run is blocked on an operator question",
                        self.recorder.run
                    ),
                );
            }
        }
    }

    async fn judgement(&mut self, id: u64, judgement: Judgement) {
        self.send(&HubToWorker::Answer(HubAnswer {
            answer: id,
            reply: Reply::Judgement(judgement),
        }))
        .await;
    }

    fn violation(&mut self, detail: String) {
        self.stopped(
            Stop::ProtocolViolation,
            "protocol_violation",
            format!("protocol_violation: {detail}"),
        );
    }

    /// Stops the worker for `stop`, recording the error `code` with
    /// `message`.
    fn stopped(&mut self, stop: Stop, code: &str, message: String) {
        self.stop = Some(stop);
        self.error = Some((code.to_owned(), message));
    }

    /// Checks the hello's login against the configured one, records what
    /// the worker applied and sends the turn's steer line.
    async fn hello(&mut self, hello: Hello) {
        let configured = match self.auth {
            LoginAuth::Subscription => AuthSource::Subscription,
            LoginAuth::ApiKey => AuthSource::ApiKey,
        };
        if hello.auth_source != configured {
            let message = format!(
                "auth_source_mismatch: worker used {}, accounts.{}.auth is {}",
                source_name(hello.auth_source),
                provider_name(self.provider),
                source_name(configured),
            );
            self.stopped(Stop::AuthMismatch, "auth_source_mismatch", message);
            return;
        }
        self.recorder
            .phase(
                RunPhaseName::Hello,
                Some(WorkerHello {
                    model_applied: hello.model_applied.clone(),
                    effort_applied: Some(hello.effort_applied.clone()),
                    sdk_version: hello.sdk_version.clone(),
                    cli_version: Some(hello.cli_version.clone()),
                    auth_source: source_name(hello.auth_source).to_owned(),
                    cache_ttl: Some(match hello.cache_ttl {
                        CacheTtl::FiveMinutes => record::CacheTtl::FiveMinutes,
                        CacheTtl::OneHour => record::CacheTtl::OneHour,
                    }),
                }),
            )
            .await;
        self.hello = Some(hello);
        if let Some(text) = self.steer.take() {
            self.send(&HubToWorker::Control(HubControl::Steer {
                priority: SteerPriority::Now,
                text,
            }))
            .await;
        }
    }

    /// Records the facts one forwarded provider message carries: the first
    /// event, the provider session and the usage of a result. A Claude
    /// message names the session in `session_id`; Codex names it in the
    /// `thread/start` answer its session forwards. A worker whose tokens
    /// pass its cap is stopped.
    async fn event(&mut self, payload: &Value) {
        self.observed.event(payload);
        let logins = &self.scheduler.logins;
        crate::scheduler::login::observe(logins, self.state, self.provider, self.auth, payload)
            .await;
        if self.stop.is_none() && self.observed.past(self.token_cap) {
            let message = format!(
                "token_cap_reached: the Run passed its cap of {} tokens",
                self.token_cap.unwrap_or_default()
            );
            self.stopped(Stop::TokenCap, "token_cap_reached", message);
        }
        if !self.first_event_seen {
            self.first_event_seen = true;
            self.recorder.phase(RunPhaseName::FirstEvent, None).await;
        }
        let session = match self.provider {
            Provider::Claude => payload.get("session_id"),
            Provider::Codex => payload.pointer("/result/thread/id"),
        };
        if self.provider_session.is_none()
            && let Some(session) = session.and_then(Value::as_str)
        {
            self.provider_session = Some(session.to_owned());
            self.recorder
                .write(Body::RunSession(RunSession {
                    run: self.recorder.run.clone(),
                    provider_session: session.to_owned(),
                }))
                .await;
        }
        if payload.get("type").and_then(Value::as_str) == Some("result")
            && let Some(hello) = &self.hello
        {
            let usage = payload.get("usage");
            let tokens = |field: &str| {
                usage
                    .and_then(|usage| usage.get(field))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            let written = tokens("cache_creation_input_tokens");
            let (write_5m, write_1h) = match hello.cache_ttl {
                CacheTtl::FiveMinutes => (written, 0),
                CacheTtl::OneHour => (0, written),
            };
            self.recorder
                .write(Body::Usage(Usage {
                    run: self.recorder.run.clone(),
                    lane: MAIN_LANE.to_owned(),
                    model: hello.model_applied.clone(),
                    input_tokens: tokens("input_tokens"),
                    output_tokens: tokens("output_tokens"),
                    cache_read_tokens: tokens("cache_read_input_tokens"),
                    cache_write_5m_tokens: write_5m,
                    cache_write_1h_tokens: write_1h,
                    cache_write_unclassed_tokens: 0,
                    reasoning_tokens: 0,
                    usage_source: UsageSource::ProviderReceipt,
                    is_cumulative: true,
                    quality: UsageQuality::Measured,
                }))
                .await;
        }
        if self.provider == Provider::Codex
            && let Some(hello) = &self.hello
        {
            for body in codex::requests::rows(self.recorder.run, &hello.model_applied, payload) {
                self.recorder.write(body).await;
            }
        }
    }

    /// Writes `message` as one line to the worker.
    async fn send(&mut self, message: &HubToWorker) {
        let mut line = serde_json::to_vec(message).unwrap_or_default();
        line.push(b'\n');
        self.write_line(&line).await;
    }

    /// Writes `line`, newline included, to the worker; a worker whose
    /// input is gone gets nothing more.
    async fn write_line(&mut self, line: &[u8]) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        let sent = match stdin.write_all(line).await {
            Ok(()) => stdin.flush().await,
            Err(error) => Err(error),
        };
        if sent.is_err() {
            self.stdin = None;
        }
    }

    /// Decides how the worker's attempt ended, given whether its process
    /// exited with success. A report seals only when every refusal of the
    /// Run was recorded; otherwise the attempt ends `no_report` with the
    /// error `denial_unrecorded`.
    ///
    /// Returns the ending and what the worker left for a later turn.
    fn ending(self, exited_ok: bool) -> (Ending, Left) {
        let exit = if exited_ok {
            Exit::Success
        } else if self.oom.as_ref().is_some_and(OomWatch::fired) {
            Exit::OutOfMemory
        } else {
            Exit::Failure
        };
        let stop = self
            .stop
            .or_else(|| self.cancel.as_ref().map(|_| Stop::Cancelled));
        let class = exit::classify(stop, self.report.is_some(), &self.observed, exit);
        let (class, error) = match (class, self.decisions.seal()) {
            (None, Err(unrecorded)) => (
                Some(RunExitClass::NoReport),
                Some(("denial_unrecorded".to_owned(), unrecorded.to_string())),
            ),
            (class, _) => (class, self.error),
        };
        let settled = exit::settle(class);
        let ending = Ending {
            status: settled.status,
            exit_class: settled.exit_class,
            salvaged: settled.salvaged,
            request: self.cancel.filter(|_| stop == Some(Stop::Cancelled)),
            error,
            report: self.report,
        };
        let left = Left {
            session: self.provider_session,
            auth: self.hello.map(|hello| hello.auth_source),
        };
        (ending, left)
    }
}

/// Waits until `deadline`; never, without one.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Kills `child` and waits for it.
async fn kill(child: &mut Child) {
    // A worker that already exited cannot be killed; the wait reaps it.
    let _ = child.kill();
    wait(child).await;
}

/// Waits for `child` to exit, killing it when it outlives [`EXIT_GRACE`].
///
/// Returns whether it exited with success.
async fn wait(child: &mut Child) -> bool {
    let deadline = Instant::now() + EXIT_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => tokio::time::sleep(EXIT_POLL).await,
            Ok(None) | Err(_) => {
                let _ = child.kill();
                return child.wait().is_ok_and(|status| status.success());
            }
        }
    }
}

/// A new provider session id for a Run: a version 4 UUID from the
/// process's random hash keys.
fn session_id() -> String {
    let bits = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(salt);
        hasher.finish()
    };
    let high = (bits(0) & !0xf000) | 0x4000;
    let low = (bits(1) & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}

/// The name a hello and `accounts.<provider>.auth` give a login source.
const fn source_name(source: AuthSource) -> &'static str {
    match source {
        AuthSource::Subscription => "subscription",
        AuthSource::ApiKey => "api_key", // pragma: allowlist secret
        AuthSource::ThirdParty => "third_party",
    }
}

const fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

const fn store_provider(provider: Provider) -> record::Provider {
    match provider {
        Provider::Claude => record::Provider::Claude,
        Provider::Codex => record::Provider::Codex,
    }
}

/// The stored form of the fall-back cause `cause`.
const fn store_fallback(cause: Cause) -> record::LaunchFallback {
    match cause {
        Cause::LoginUnset => record::LaunchFallback::LoginUnset,
        Cause::LoginNone => record::LaunchFallback::LoginNone,
        Cause::RateLimited => record::LaunchFallback::RateLimited,
        Cause::Unavailable => record::LaunchFallback::Unavailable,
        Cause::Entitlement => record::LaunchFallback::Entitlement,
    }
}

const fn store_activity(activity: Activity) -> record::Activity {
    match activity {
        Activity::Research => record::Activity::Research,
        Activity::Plan => record::Activity::Plan,
        Activity::Design => record::Activity::Design,
        Activity::Implement => record::Activity::Implement,
        Activity::Test => record::Activity::Test,
        Activity::Review => record::Activity::Review,
        Activity::Integrate => record::Activity::Integrate,
        Activity::Commit => record::Activity::Commit,
        Activity::Release => record::Activity::Release,
        Activity::Deploy => record::Activity::Deploy,
        Activity::Operate => record::Activity::Operate,
        Activity::None => record::Activity::None,
    }
}

// The jail-off backend runs on Linux only, so the Runs these tests launch
// do too.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::Arc;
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

    use eawf_model::keys::RunKey;
    use eawf_model::run::{RunBinding, RunRecord};
    use eawf_model::status::RunStatus;
    use eawf_store::log::NewRecord;
    use eawf_store::record::{Body, EntityCreated, EntityRow, RequestStamp};

    use super::{Launcher, WorkerProgram, Workers};
    use crate::ops::Call;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::{Hub, HubParts};
    use crate::transport::PeerIdentity;

    pub(crate) type TestResult = Result<(), Box<dyn Error>>;

    /// The branch the fixture's main checkout has checked out.
    const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

    /// The one Task of the fixture.
    pub(crate) const TASK: &str = "ABC-0001";

    /// A user layer that sets the Claude login.
    pub(crate) const SUBSCRIPTION: &str =
        "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n";

    /// How long a test waits for a Run's record.
    const RECORD_WAIT: Duration = Duration::from_secs(60);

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

    pub(crate) fn repo_at(dir: &Path) -> Repo {
        Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        }
    }

    /// The fake worker of eawf-testkit, built into the profile folder of
    /// this test binary: the folder above it that holds the `eawfd` the
    /// test build made, whether Cargo put the test binary in `deps/` or in
    /// its build folder.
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

    /// The fake worker playing `scenario`.
    pub(crate) fn scenario(name: &str) -> Result<Launcher, Box<dyn Error>> {
        Ok(Launcher::Program(WorkerProgram {
            program: fake_worker()?.into_os_string(),
            args: vec![name.into()],
            folders: Vec::new(),
            contract: None,
        }))
    }

    /// A hub over one managed repository `ABC` holding the Task
    /// `ABC-0001`, whose Runs launch `launcher` with the jail off, on the
    /// production provider list, with the `claude` on the workers' `PATH`
    /// certified, under the user layer `user_layer`.
    pub(crate) struct Fixture {
        _root: TempDir,
        pub(crate) main: PathBuf,
        pub(crate) hub: Arc<Hub>,
    }

    impl Fixture {
        pub(crate) async fn new(
            launcher: Launcher,
            user_layer: &str,
        ) -> Result<Self, Box<dyn Error>> {
            Self::with(launcher, user_layer, |_| ()).await
        }

        /// [`Fixture::new`] with the workers changed by `adjust` before the
        /// hub starts.
        pub(crate) async fn with(
            launcher: Launcher,
            user_layer: &str,
            adjust: impl FnOnce(&mut Workers),
        ) -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            let base = fs::canonicalize(root.path())?;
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
            let instance = Instance::parse("test-workers")?;
            let identity = Identity::running(instance.clone(), home);
            let user = User {
                system: System::host(),
                env: [("EAWF_HOME", base.join("eawf"))]
                    .into_iter()
                    .collect::<Env>(),
                home: operator,
            };
            // A coverage run's profile pattern, absolute, so the workers
            // started in the Task worktree write their profiles beside the
            // test's and not into the worktree the tests read.
            let env = std::env::var_os("LLVM_PROFILE_FILE")
                .map(|profile| {
                    std::path::absolute(profile)
                        .map(|path| ("LLVM_PROFILE_FILE".into(), path.into_os_string()))
                })
                .transpose()?
                .into_iter()
                .collect::<HubEnv>();
            let mut workers = Workers::new(&identity, &user, env);
            fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
            fs::write(&workers.user_config, user_layer)?;
            workers.launcher = launcher;
            workers.confinement = Confinement::Off;
            adjust(&mut workers);
            if let Some(claude) = crate::worker::cli::adapter::resolve(&workers.env) {
                crate::worker::cli::certify::record_for_test(&workers.certifications, &claude)?;
            }
            let repos = Repos::new(Settings::new(WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance,
            }));
            let hub = Arc::new(Hub::new(HubParts {
                workers,
                scheduler: crate::scheduler::queue::Scheduler::new(|| Ok(u64::MAX)),
                ..HubParts::new(PeerIdentity::Uid(0), repos, RegistryTask::load(identity))
            }));
            let fixture = Self {
                _root: root,
                main,
                hub,
            };
            let urn = Urn::new(UrnTarget::Entity {
                workspace: "ABC".parse()?,
                project: "ABC".parse()?,
                repository: "ABC".parse()?,
                key: EntityKey::Task(TASK.parse()?),
            })?;
            let created = fixture
                .call(
                    "domain.task.create",
                    json!({
                        "urn": urn.to_string(),
                        "expected_revision": 0,
                        "idempotency_key": "task",
                        "actor": "operator:OP-0001",
                        "spec": {"key": TASK, "title": "Do the work", "intent": "The work."},
                    }),
                )
                .await?;
            if created["status"] != "ok" {
                return Err(format!("the Task was not created: {created}").into());
            }
            Ok(fixture)
        }

        /// Calls `method` with `params` from the main checkout.
        async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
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

        /// Dispatches the Task under `key` and returns the answer.
        pub(crate) async fn dispatch(&self, key: &str) -> Result<Value, Box<dyn Error>> {
            self.call(
                "runtime.task.dispatch",
                json!({"task": TASK, "idempotency_key": key}),
            )
            .await
        }

        /// Dispatches the Task and returns the Run it started.
        pub(crate) async fn run(&self) -> Result<String, Box<dyn Error>> {
            let answer = self.dispatch("dispatch").await?;
            answer["run"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("the dispatch started no Run: {answer}").into())
        }

        /// Sends `control` to `run` under `key`.
        pub(crate) async fn control(
            &self,
            run: &str,
            control: Value,
            key: &str,
        ) -> Result<Value, Box<dyn Error>> {
            let mut params = control;
            params["run"] = json!(run);
            params["idempotency_key"] = json!(key);
            self.call("runtime.run.control.request", params).await
        }

        /// Every record of the repository's logs, as written.
        pub(crate) fn records(&self) -> Result<Vec<Value>, Box<dyn Error>> {
            let log = repo_at(&self.main).runtime_path(RuntimeKind::Log);
            let mut records = Vec::new();
            for entry in fs::read_dir(log)? {
                for line in fs::read_to_string(entry?.path())?.lines() {
                    records.push(serde_json::from_str(line)?);
                }
            }
            Ok(records)
        }

        /// The records of `kind` about `run`.
        pub(crate) fn of(&self, kind: &str, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            Ok(self
                .records()?
                .into_iter()
                .filter(|record| record["kind"] == kind && record["data"]["run"] == run)
                .map(|record| record["data"].clone())
                .collect())
        }

        /// Waits for the first record of `kind` about `run` that `select`
        /// accepts.
        pub(crate) async fn wait_for(
            &self,
            kind: &str,
            run: &str,
            select: impl Fn(&Value) -> bool,
        ) -> Result<Value, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            loop {
                if let Some(found) = self.of(kind, run)?.into_iter().find(|data| select(data)) {
                    return Ok(found);
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("no {kind} record of {run} came").into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// Waits for the ending `run.status` of `run`.
        pub(crate) async fn ended(&self, run: &str) -> Result<Value, Box<dyn Error>> {
            self.wait_for("run.status", run, |data| {
                ["COMPLETED", "FAILED", "CANCELLED"]
                    .contains(&data["status"].as_str().unwrap_or(""))
            })
            .await
        }

        /// The Run home of `run`.
        fn run_home(&self, run: &str) -> PathBuf {
            self.hub.workers.runs.join(run)
        }
    }

    /// The refusal codes of a refused answer.
    pub(crate) fn codes(answer: &Value) -> Vec<String> {
        answer["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|error| error["code"].as_str().map(str::to_owned))
            .collect()
    }

    /// Whether a process runs the program `program` in the folder `cwd`.
    fn runs_in(program: &Path, cwd: &Path) -> bool {
        let (Ok(program), Ok(entries)) = (fs::canonicalize(program), fs::read_dir("/proc")) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let dir = entry.path();
            fs::read_link(dir.join("exe")).is_ok_and(|exe| exe == program)
                && fs::read_link(dir.join("cwd")).is_ok_and(|dir| dir == cwd)
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_report_ends_fail() -> TestResult {
        let fixture = Fixture::new(scenario("no_report")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "no_report", "{ended}");
        assert!(!fixture.run_home(&run).exists(), "the Run home is removed");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_auth_source_mismatch_ends_auth_mismatch_with_no_retry() -> TestResult {
        let fixture = Fixture::new(scenario("wrong_auth")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "auth_mismatch", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "auth_source_mismatch");
        assert_eq!(
            errors[0]["message"],
            "auth_source_mismatch: worker used third_party, accounts.claude.auth is subscription"
        );
        assert!(
            fixture
                .of("run.phase", &run)?
                .iter()
                .all(|phase| phase["phase"] != "hello"),
            "a refused hello is not recorded as applied"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let opened = fixture
            .records()?
            .into_iter()
            .filter(|record| record["kind"] == "run.open")
            .count();
        assert_eq!(opened, 1, "no retry Run follows");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_records_model_and_effort_applied() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert!(ended.get("exit_class").is_none(), "{ended}");
        let hello = fixture
            .wait_for("run.phase", &run, |data| data["phase"] == "hello")
            .await?;
        assert_eq!(hello["hello"]["model_applied"], "fake-model");
        assert_eq!(hello["hello"]["effort_applied"], "high");
        assert_eq!(hello["hello"]["auth_source"], "subscription");
        assert_eq!(hello["hello"]["cache_ttl"], "5m");
        let launch = fixture.of("run.launch", &run)?;
        assert_eq!(launch.len(), 1, "{launch:?}");
        assert_eq!(launch[0]["provider"], "claude");
        assert_eq!(launch[0]["driver"], "sdk");
        assert_eq!(launch[0]["auth"], "subscription");
        assert!(
            launch[0]["policy_digest"]
                .as_str()
                .is_some_and(|digest| digest.starts_with("sha256:")),
            "{launch:?}"
        );
        let session = fixture.of("run.session", &run)?;
        assert_eq!(session.len(), 1, "{session:?}");
        assert_eq!(session[0]["provider_session"], "fake-session");
        let phases: Vec<Value> = fixture
            .of("run.phase", &run)?
            .into_iter()
            .map(|phase| phase["phase"].clone())
            .collect();
        assert_eq!(phases, ["admitted", "spawned", "hello", "first_event"]);

        let again = fixture.dispatch("dispatch").await?;
        assert_eq!(again["run"], run.as_str(), "{again}");
        assert_eq!(again["replayed"], true, "{again}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_of_the_result_is_recorded_as_one_cumulative_reading() -> TestResult {
        let fixture = Fixture::new(scenario("usage")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        fixture.ended(&run).await?;

        let usage = fixture.of("usage", &run)?;
        assert_eq!(usage.len(), 1, "{usage:?}");
        assert_eq!(usage[0]["input_tokens"], 3000);
        assert_eq!(usage[0]["output_tokens"], 1500);
        assert_eq!(usage[0]["model"], "fake-model");
        assert_eq!(usage[0]["is_cumulative"], true);
        assert_eq!(usage[0]["usage_source"], "provider_receipt");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_line_ends_the_run_with_protocol_violation() -> TestResult {
        let fixture = Fixture::new(scenario("bad_line")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "protocol_violation", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors[0]["code"], "protocol_violation");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worker_exiting_with_an_error_and_no_report_ends_as_a_crash() -> TestResult {
        let fixture = Fixture::new(scenario("crash")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "crash", "{ended}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn steer_interrupt_and_cancel_reach_the_worker_in_its_own_worktree() -> TestResult {
        let worker = fake_worker()?;
        let root = tempfile::tempdir()?;
        let seen = fs::canonicalize(root.path())?.join("seen.jsonl");
        // The shell copies what the worker writes, so the test reads which
        // hub messages reached it.
        let launcher = Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "\"$0\" sleep | tee \"$1\"".into(),
                worker.clone().into_os_string(),
                seen.clone().into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |data| data["phase"] == "hello")
            .await?;

        assert!(
            fixture.run_home(&run).join("out").is_dir(),
            "the Run home holds out/"
        );
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert!(
            tree.join(".gitignore").is_file(),
            "the Task worktree is checked out"
        );
        let branch = eawf_layout::process::command("git")
            .arg("-C")
            .arg(&tree)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()?;
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            "feature/abc-v0.1-abc-0001"
        );
        assert!(
            runs_in(&worker, &tree),
            "the worker works in the Task worktree"
        );

        let steer = fixture
            .control(
                &run,
                json!({"control": "steer", "text": "look again"}),
                "steer",
            )
            .await?;
        assert_eq!(steer["status"], "RUNNING", "{steer}");
        assert_eq!(steer["replayed"], false, "{steer}");
        let replay = fixture
            .control(
                &run,
                json!({"control": "steer", "text": "look again"}),
                "steer",
            )
            .await?;
        assert_eq!(replay["replayed"], true, "{replay}");
        let interrupt = fixture
            .control(&run, json!({"control": "interrupt"}), "interrupt")
            .await?;
        assert_eq!(interrupt["control"], "interrupt", "{interrupt}");
        let cancel = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["exit_class"], "cancelled", "{ended}");
        let received: Vec<Value> = fs::read_to_string(&seen)?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["payload"]["type"] == "fake_worker.received")
            .map(|line| line["payload"]["message"].clone())
            .collect();
        assert_eq!(
            received,
            [
                json!({"kind": "steer", "priority": "next", "text": "look again"}),
                json!({"kind": "interrupt"}),
                json!({"kind": "cancel"}),
            ],
            "each control reached the worker once, in order"
        );
        assert!(!fixture.run_home(&run).exists(), "the Run home is removed");

        let replayed = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(replayed["replayed"], true, "{replayed}");
        assert_eq!(replayed["status"], "CANCELLED", "{replayed}");
        let late = fixture
            .control(&run, json!({"control": "interrupt"}), "late")
            .await?;
        assert_eq!(codes(&late), ["illegal_transition"], "{late}");
        let unknown = fixture
            .control("RUN-09999999", json!({"control": "interrupt"}), "unknown")
            .await?;
        assert_eq!(codes(&unknown), ["identity_not_found"], "{unknown}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_backend_refuses_run_and_starts_no_process() -> TestResult {
        let worker = fake_worker()?;
        let absent = tempfile::tempdir()?;
        let bwrap = absent.path().join("bwrap");
        let fixture = Fixture::with(scenario("sleep")?, SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.bwrap = bwrap.clone();
        })
        .await?;

        let answer = fixture.dispatch("dispatch").await?;
        assert_eq!(codes(&answer), ["jail_unavailable"], "{answer}");
        assert!(
            answer["errors"][0]["message"]
                .as_str()
                .is_some_and(|message| message.ends_with("is not installed")),
            "{answer}"
        );
        assert!(
            fixture
                .records()?
                .iter()
                .all(|record| record["kind"] != "run.open"),
            "no Run opened"
        );
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert!(!tree.exists(), "no worktree was made");
        assert!(!runs_in(&worker, &tree), "no worker process started");
        assert!(
            !fixture.hub.workers.runs.exists()
                || fs::read_dir(&fixture.hub.workers.runs)?.next().is_none(),
            "no Run home was made"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guard_requests_are_answered_and_each_decision_recorded() -> TestResult {
        let worker = fake_worker()?;
        let root = tempfile::tempdir()?;
        let seen = fs::canonicalize(root.path())?.join("seen.jsonl");
        // The shell puts three guard requests after the fake worker's hello
        // and copies what the hub answers, so the test reads both sides.
        let script = r#"
judge() {
  printf '{"kind":"guard.judge","id":%s,"run":"%s","tool":"Bash","class":"%s","target_class":"%s","input_digest":"sha256:%s"}\n' \
    "$1" "$EAWF_RUN" "$2" "$3" 0000000000000000000000000000000000000000000000000000000000000000
}
exec 3<&0
cat <&3 > "$1" &
"$0" report < /dev/null | {
  IFS= read -r hello
  printf '%s\n' "$hello"
  judge 1 git.write git_local
  judge 2 fs.read_path outside
  judge 3 hub.read_tool hub
  cat
}
wait
"#;
        let launcher = Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                worker.into_os_string(),
                seen.clone().into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let launch = fixture.of("run.launch", &run)?;
        let rows = fixture.of("sandbox_decision", &run)?;
        let shape: Vec<(Value, Value, Value, Value)> = rows
            .iter()
            .map(|row| {
                assert_eq!(row["policy_digest"], launch[0]["policy_digest"], "{row}");
                (
                    row["tier"].clone(),
                    row["decision"].clone(),
                    row["rule_id"].clone(),
                    row["target_class"].clone(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (
                    json!(1),
                    json!("deny"),
                    json!("git.write"),
                    json!("git_local")
                ),
                (
                    json!(2),
                    json!("deny"),
                    json!("fs.read_path"),
                    json!("outside")
                ),
                (
                    json!(1),
                    json!("allow"),
                    json!("hub.read_tool"),
                    json!("hub")
                ),
            ]
        );
        let answers: Vec<(Value, Value)> = fs::read_to_string(&seen)?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|line| {
                let judgement = &line["reply"]["judgement"];
                (line["answer"].clone(), judgement["decision"].clone())
            })
            .collect();
        assert_eq!(
            answers,
            [
                (json!(1), json!("deny")),
                (json!(2), json!("review")),
                (json!(2), json!("deny")),
                (json!(3), json!("allow")),
            ],
            "a reviewed request gets review, then the review's decision"
        );
        Ok(())
    }

    /// A folder holding a `codex` that plays one recorded turn.
    fn fake_codex() -> Result<TempDir, Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::worker::codex::session::tests::FAKE_APP_SERVER;

        let folder = tempfile::tempdir()?;
        let codex = folder.path().join("codex");
        let transcript =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex/turn-report.jsonl");
        fs::write(
            &codex,
            format!(
                "#!/bin/sh\nset -- '{}'\n{FAKE_APP_SERVER}",
                transcript.display()
            ),
        )?;
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755))?;
        Ok(folder)
    }

    /// Puts the folder `codex` on the `PATH` of `workers` and signs their
    /// operator in to Codex.
    fn with_codex(workers: &mut Workers, codex: &TempDir) -> std::io::Result<()> {
        workers
            .env
            .insert("PATH".into(), codex.path().as_os_str().to_owned());
        let store = workers.operator_home.join(".codex");
        fs::create_dir_all(&store)?;
        fs::write(store.join("auth.json"), "{}")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_workers_list_both_providers_and_prepare_gates_each_driver() -> TestResult {
        let cli = format!(
            "{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n\
             [routing.fallback]\non = [\"unavailable\"]\nto = [\"codex\"]\n"
        );
        let none = Fixture::new(Launcher::Drivers, &cli).await?;
        assert_eq!(
            none.hub.workers.availability().certified,
            [Provider::Claude, Provider::Codex]
        );
        let refused = none.dispatch("dispatch").await?;
        assert_eq!(codes(&refused), ["driver_not_certified"], "{refused}");
        assert!(
            none.records()?
                .iter()
                .all(|record| record["kind"] != "run.open"),
            "no Run opened"
        );

        let folder = fake_codex()?;
        let fixture = Fixture::with(Launcher::Drivers, &cli, |workers| {
            with_codex(workers, &folder).unwrap();
        })
        .await?;
        let run = fixture.run().await?;
        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(fixture.of("run.open", &run)?.len(), 1);
        let launch = fixture.of("run.launch", &run)?;
        assert_eq!(launch.len(), 1, "{launch:?}");
        assert_eq!(launch[0]["provider"], "codex", "{launch:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_workers_start_an_sdk_run_when_the_worker_sdk_is_installed() -> TestResult {
        let fake = crate::worker::claude_sdk::tests::FakeInstall::new(true)?;
        let install = fake.install.clone();
        let fixture = Fixture::with(Launcher::Drivers, SUBSCRIPTION, |workers| {
            workers.claude_sdk = install;
            workers.env.insert("PATH".into(), "/usr/bin".into());
        })
        .await?;

        let answer = fixture.dispatch("dispatch").await?;
        assert_eq!(answer["driver_fallback"], Value::Null, "{answer}");
        let run = answer["run"].as_str().ok_or("no Run")?;
        fixture.ended(run).await?;
        assert_eq!(fixture.of("run.open", run)?.len(), 1);
        let launch = fixture.of("run.launch", run)?;
        assert_eq!(launch.len(), 1, "{launch:?}");
        assert_eq!(launch[0]["provider"], "claude", "{launch:?}");
        assert_eq!(launch[0]["driver"], "sdk", "{launch:?}");
        assert_eq!(launch[0].get("fallback"), Some(&Value::Null), "{launch:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unset_claude_login_starts_a_codex_run_and_opens_one_login_question() -> TestResult {
        let codex = fake_codex()?;
        let fixture = Fixture::with(Launcher::Drivers, "schema_version = \"2.0\"\n", |workers| {
            with_codex(workers, &codex).unwrap()
        })
        .await?;
        for key in ["first", "second"] {
            let answer = fixture.dispatch(key).await?;
            let run = answer["run"].as_str().ok_or("no Run")?;
            let ended = fixture.ended(run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            let launch = fixture.of("run.launch", run)?;
            assert_eq!(launch.len(), 1, "{launch:?}");
            assert_eq!(launch[0]["provider"], "codex", "{launch:?}");
            assert_eq!(launch[0]["fallback"], "login_unset", "{launch:?}");
        }
        let questions = || -> Result<usize, Box<dyn Error>> {
            Ok(fixture
                .records()?
                .iter()
                .filter(|record| record["kind"] == "question.set")
                .count())
        };
        // The question opens beside the Run, so it may come after its end.
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        while questions()? == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no login question came"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The lock is held through each raise, so none is half done here.
        drop(fixture.hub.workers.raising_login.lock().await);
        assert_eq!(questions()?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unset_login_answers_the_session_fallback_and_an_unknown_task_is_refused()
    -> TestResult {
        // With no codex on the hub's `PATH` the route has no provider left.
        let fixture = Fixture::new(Launcher::Drivers, "schema_version = \"2.0\"\n").await?;

        let answer = fixture.dispatch("dispatch").await?;
        assert_eq!(answer["run"], Value::Null, "{answer}");
        assert_eq!(
            answer["driver_fallback"],
            json!({"driver": "session", "cause": "login_unset"}),
            "{answer}"
        );
        let unknown = fixture
            .call(
                "runtime.task.dispatch",
                json!({"task": "ABC-0999", "idempotency_key": "unknown"}),
            )
            .await?;
        assert_eq!(codes(&unknown), ["identity_not_found"], "{unknown}");
        Ok(())
    }

    /// A user layer whose Tasks run on Codex.
    const ON_CODEX: &str = "schema_version = \"2.0\"\n[routing.routes]\n\
         implement = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n\
         [routing.fallback]\non = [\"unavailable\"]\nto = [\"codex\"]\n";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fallback_without_its_login_answers_the_session_and_opens_the_login_question()
    -> TestResult {
        let codex = fake_codex()?;
        let signed_out = |workers: &mut Workers| {
            with_codex(workers, &codex).unwrap();
            fs::remove_file(workers.operator_home.join(".codex/auth.json")).unwrap();
        };
        let fixture =
            Fixture::with(Launcher::Drivers, "schema_version = \"2.0\"\n", signed_out).await?;
        let answer = fixture.dispatch("dispatch").await?;
        assert_eq!(
            answer["driver_fallback"],
            json!({"driver": "session", "cause": "login_unset"}),
            "{answer}"
        );
        let records = fixture.records()?;
        let count = |kind: &str| {
            records
                .iter()
                .filter(|record| record["kind"] == kind)
                .count()
        };
        assert_eq!(count("question.set"), 1);
        assert_eq!(count("run.open"), 0);

        let named = Fixture::with(Launcher::Drivers, ON_CODEX, signed_out).await?;
        let refused = named.dispatch("dispatch").await?;
        assert_eq!(codes(&refused), ["login_missing"], "{refused}");
        Ok(())
    }

    /// Writes an executable file at `path`, with its folders.
    fn executable(path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        fs::create_dir_all(path.parent().unwrap_or(path))?;
        fs::write(path, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
    }

    /// Signs the operator of `workers` in to Codex and puts the folders
    /// `path` on their `PATH`.
    fn signed_in(workers: &mut Workers, path: &[&Path]) -> std::io::Result<()> {
        let path = std::env::join_paths(path).map_err(std::io::Error::other)?;
        workers.env.insert("PATH".into(), path);
        let store = workers.operator_home.join(".codex");
        fs::create_dir_all(&store)?;
        fs::write(store.join("auth.json"), "{}")
    }

    /// Dispatches on a hub whose workers `install` changed, and checks that
    /// the refusal names the folder `install` returned and no Run opened.
    async fn refuses_the_folder(
        user_layer: &str,
        install: impl FnOnce(&mut Workers) -> std::io::Result<PathBuf>,
    ) -> TestResult {
        let mut folder = Ok(PathBuf::new());
        let fixture = Fixture::with(Launcher::Drivers, user_layer, |workers| {
            folder = install(workers);
        })
        .await?;
        let folder = folder?;
        let refused = fixture.dispatch("dispatch").await?;
        assert_eq!(codes(&refused), ["driver_not_certified"], "{refused}");
        let message = refused["errors"][0]["message"].as_str().unwrap_or("");
        assert!(
            message.contains(&format!("{} ", folder.display()))
                && message.contains("into a folder of its own"),
            "{message}"
        );
        assert!(
            fixture
                .records()?
                .iter()
                .all(|record| record["kind"] != "run.open"),
            "no Run opened"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_program_in_or_above_the_operator_home_starts_no_run() -> TestResult {
        refuses_the_folder(ON_CODEX, |workers| {
            let home = workers.operator_home.clone();
            executable(&home.join("codex"))?;
            signed_in(workers, &[&home])?;
            Ok(home)
        })
        .await?;
        refuses_the_folder(ON_CODEX, |workers| {
            let above = fs::canonicalize(workers.operator_home.join(".."))?;
            executable(&above.join("codex"))?;
            signed_in(workers, &[&above])?;
            Ok(above)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_program_linked_into_the_operator_home_starts_no_run() -> TestResult {
        refuses_the_folder(ON_CODEX, |workers| {
            let home = workers.operator_home.clone();
            let binary = home.join("codex-x86_64-unknown-linux-musl");
            executable(&binary)?;
            let bin = home.join(".local/bin");
            fs::create_dir_all(&bin)?;
            std::os::unix::fs::symlink(&binary, bin.join("codex"))?;
            signed_in(workers, &[&bin])?;
            Ok(home)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_in_the_operator_home_starts_no_codex_run() -> TestResult {
        refuses_the_folder(ON_CODEX, |workers| {
            let home = workers.operator_home.clone();
            let entry = home.join("npm/lib/node_modules/@openai/codex/bin/codex.js");
            executable(&entry)?;
            executable(&home.join("node"))?;
            let bin = home.join("npm/bin");
            fs::create_dir_all(&bin)?;
            std::os::unix::fs::symlink(&entry, bin.join("codex"))?;
            signed_in(workers, &[&bin, &home])?;
            Ok(home)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_in_the_operator_home_starts_no_claude_run() -> TestResult {
        // The route falls back to a Codex that is not installed; the answer
        // still names the folder.
        let fake = crate::worker::claude_sdk::tests::FakeInstall::new(true)?;
        refuses_the_folder(SUBSCRIPTION, |workers| {
            let home = workers.operator_home.clone();
            executable(&home.join("node"))?;
            workers.claude_sdk = fake.install.clone();
            workers.claude_sdk.node = home.join("node");
            Ok(home)
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_reports_the_runs_live_when_it_began() -> TestResult {
        let folder = tempfile::tempdir()?;
        let finish = folder.path().join("finish");
        let script = "until [ -e \"$1\" ]; do sleep 0.05; done; exec \"$0\" report";
        let launcher = Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                fake_worker()?.into_os_string(),
                finish.clone().into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        fixture.run().await?;
        assert_eq!(*fixture.hub.workers.live_runs().borrow(), 1);

        let call = Call {
            hub: Arc::clone(&fixture.hub),
            params: json!({"now": false}),
        };
        let mut drain = std::pin::pin!(fixture.hub.dispatch.call("hub.drain", call));
        // One poll begins the drain, which then waits for the Run.
        let begun = tokio::time::timeout(Duration::ZERO, drain.as_mut()).await;
        assert!(begun.is_err(), "the drain did not wait: {begun:?}");
        fs::write(&finish, "")?;
        let answer = tokio::time::timeout(RECORD_WAIT, drain).await??;
        assert_eq!(answer["live_runs"], 1, "{answer}");
        Ok(())
    }

    /// `git <args>` in `dir`, its standard output.
    fn git_out(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = eawf_layout::process::command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!("git {} failed", args.join(" ")).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// A worker that edits two files in its worktree and whose report
    /// lists one of them.
    fn editing_worker() -> Result<Launcher, Box<dyn Error>> {
        let script = r#"
printf 'listed\n' > listed.txt
printf 'unlisted\n' > unlisted.txt
"$0" report < /dev/null | sed 's/"changed_paths":\[\]/"changed_paths":["listed.txt"]/'
"#;
        Ok(Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec!["-c".into(), script.into(), fake_worker()?.into_os_string()],
            folders: Vec::new(),
            contract: None,
        }))
    }

    /// Dispatches the fixture's Task as a dispatch does, with the Run
    /// naming `batch` as the Task's Batch.
    ///
    /// Returns the Run's key.
    async fn run_in_batch(fixture: &Fixture, batch: &str) -> Result<String, Box<dyn Error>> {
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let mut start =
            crate::ops::dispatch::start_for(&fixture.hub, &state, &TASK.parse()?, run.clone())
                .map_err(|no_start| format!("{no_start:?}"))?;
        start.batch = Some(batch.parse()?);
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::EntityCreated(EntityCreated {
                    request: RequestStamp::new("task.dispatch", "batched", &json!({}))?,
                    entity: EntityRow::Run(RunRecord {
                        key: run.clone(),
                        binding: RunBinding::Task(start.task.clone()),
                        status: RunStatus::Queued,
                        exit_class: None,
                        salvaged: false,
                        retry_of: None,
                        interrupted_cause: None,
                        worktree_disposition: None,
                    }),
                }),
            })?
            .await?;
        let channels = fixture
            .hub
            .workers
            .register(run.clone(), state.project().clone());
        fixture
            .hub
            .scheduler
            .submit(&fixture.hub, state, start, channels)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        Ok(run.as_str().to_owned())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commits_reported_paths_of_a_completed_run_through_its_supervisor() -> TestResult {
        let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
        let run = run_in_batch(&fixture, "BAT-0001").await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert_eq!(
            git_out(&tree, &["show", "--name-only", "--format=%s", "HEAD"])?,
            "Do the work\n\nlisted.txt\n"
        );
        assert_eq!(
            git_out(&tree, &["log", "-1", "--format=%(trailers:only,unfold)"])?,
            "Batch: BAT-0001\nTask: ABC-0001\n\n"
        );
        assert_eq!(
            git_out(
                &tree,
                &["status", "--porcelain=v1", "--untracked-files=all"]
            )?,
            "?? unlisted.txt\n",
            "the unreported change stays out of the commit, unstaged"
        );
        let head = git_out(&tree, &["rev-parse", "HEAD"])?;
        let steps = fixture.of("batch.step", &run)?;
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0]["step"], "committed");
        assert_eq!(steps[0]["ref"]["sha"], head.trim());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_completed_run_with_no_batch_records_commit_unbatched_and_commits_nothing()
    -> TestResult {
        let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
        let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "commit_unbatched");
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
        assert!(fixture.of("batch.step", &run)?.is_empty());
        Ok(())
    }

    /// Sends `CONNECT <host>:443` to the egress proxy at `socket` and
    /// returns the reply head, off the runtime, as the proxy waits on the
    /// runtime for its decision row.
    async fn connect_reply(socket: PathBuf, host: &str) -> Result<String, Box<dyn Error>> {
        let request = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n");
        let head = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            use std::io::{Read as _, Write as _};
            let mut client = std::os::unix::net::UnixStream::connect(&socket)?;
            client.set_read_timeout(Some(RECORD_WAIT))?;
            client.write_all(request.as_bytes())?;
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") && client.read(&mut byte)? == 1 {
                head.push(byte[0]);
            }
            Ok(String::from_utf8_lossy(&head).into_owned())
        })
        .await??;
        Ok(head)
    }

    /// The `decision`, `rule_id`, `class` and `target_class` of one
    /// sandbox decision row.
    type DecisionRow = (Value, Value, Value, Value);

    /// The [`DecisionRow`] of each sandbox decision row of `run`.
    fn decision_rows(fixture: &Fixture, run: &str) -> Result<Vec<DecisionRow>, Box<dyn Error>> {
        Ok(fixture
            .of("sandbox_decision", run)?
            .iter()
            .map(|row| {
                (
                    row["decision"].clone(),
                    row["rule_id"].clone(),
                    row["class"].clone(),
                    row["target_class"].clone(),
                )
            })
            .collect())
    }

    /// Dispatches the sleeping fake worker under `user_layer` in a fixture
    /// `prepare` adjusts first, and returns the fixture, the Run and its
    /// proxy socket once the worker said hello.
    async fn sleeping_run(
        user_layer: &str,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> Result<(Fixture, String, PathBuf), Box<dyn Error>> {
        let fixture = Fixture::new(scenario("sleep")?, user_layer).await?;
        prepare(&fixture.main)?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |data| data["phase"] == "hello")
            .await?;
        let socket = fixture.run_home(&run).join("proxy.sock");
        Ok((fixture, run, socket))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_serves_the_run_socket_while_the_run_lives_and_removes_it_at_the_end()
    -> TestResult {
        let (fixture, run, socket) = sleeping_run(SUBSCRIPTION, |_| Ok(())).await?;

        let reply = connect_reply(socket.clone(), "refused.example").await?;
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(
            reply.contains("\r\nX-Eawf-Denial: egress.default_deny host=refused.example\r\n"),
            "{reply}"
        );
        assert_eq!(
            decision_rows(&fixture, &run)?,
            [(
                json!("deny"),
                json!("egress.default_deny"),
                json!("egress"),
                json!("web")
            )],
            "the refusal is one row, written before the reply"
        );

        let cancel = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        fixture.ended(&run).await?;
        assert!(!socket.exists(), "the proxy socket is gone with the Run");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_grants_the_hosts_of_network_allow_run() -> TestResult {
        let layer = format!("{SUBSCRIPTION}[network.allow]\nrun = [\"granted.example\"]\n");
        let (fixture, run, socket) = sleeping_run(&layer, |_| Ok(())).await?;

        // The granted host is allowed, whether or not it resolves.
        let reply = connect_reply(socket, "granted.example").await?;
        assert!(!reply.contains("X-Eawf-Denial"), "{reply}");
        assert_eq!(
            decision_rows(&fixture, &run)?,
            [(
                json!("allow"),
                json!("egress.allow_list"),
                json!("egress"),
                json!("granted")
            )]
        );
        fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        fixture.ended(&run).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_refuses_the_host_of_origin_as_git_remote() -> TestResult {
        // The origin host is refused even where a grant names it.
        let layer = format!("{SUBSCRIPTION}[network.allow]\nrun = [\"git.example\"]\n");
        let (fixture, run, socket) = sleeping_run(&layer, |main| {
            git(
                main,
                &["remote", "add", "origin", "https://git.example/a.git"],
            )
        })
        .await?;

        let reply = connect_reply(socket, "git.example").await?;
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(
            reply.contains("\r\nX-Eawf-Denial: egress.git_remote host=git.example\r\n"),
            "{reply}"
        );
        assert_eq!(
            decision_rows(&fixture, &run)?,
            [(
                json!("deny"),
                json!("egress.git_remote"),
                json!("egress"),
                json!("git_remote")
            )]
        );
        fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        fixture.ended(&run).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxy_a_jailed_run_without_the_relay_binary_is_refused_jail_unavailable() -> TestResult
    {
        let worker = fake_worker()?;
        let absent = tempfile::tempdir()?;
        let relay = absent.path().join("eawf-jail-relay");
        let fixture = Fixture::with(scenario("sleep")?, SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            // Any file stands in for bubblewrap: the Run ends before it
            // would start.
            workers.bwrap.clone_from(&worker);
            workers.relay.clone_from(&relay);
        })
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "jail_unavailable", "{errors:?}");
        assert!(
            errors[0]["message"]
                .as_str()
                .is_some_and(|message| message.contains(&relay.display().to_string())),
            "{errors:?}"
        );
        assert!(
            fixture
                .of("run.phase", &run)?
                .iter()
                .all(|phase| phase["phase"] != "spawned"),
            "no process started"
        );
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert!(!runs_in(&worker, &tree), "no worker process runs");
        Ok(())
    }
}
