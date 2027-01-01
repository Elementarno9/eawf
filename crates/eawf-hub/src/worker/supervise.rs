//! Supervising one worker Run from launch to its report.
//!
//! A dispatch prepares the Run's [`Start`] and hands it to [`supervise`],
//! which runs on its own task: it writes the Run's opening records,
//! creates the Run home and the Task worktree, starts the worker through
//! the jail launcher, reads the worker protocol from its standard output,
//! answers its requests, passes the controls of the Run on to it, and
//! writes the Run's ending once the worker is gone. The worker's output is
//! untrusted: every line is read by the protocol's closed model.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::ffi::OsString;
use std::fs::DirBuilder;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use eawf_config::model::{ClaudeAuth, ClaudeDriver, Provider};
use eawf_git::worktree::{self, TaskWorktree};
use eawf_hook::rules::{RuleId, Tier};
use eawf_jail::Confinement;
use eawf_jail::activity::Activity;
use eawf_jail::credential::{Credential, CredentialError, Login, Provider as Family};
use eawf_jail::env::{HubEnv, RunEnv, jail_env};
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_jail::proxy::server::{DecisionSink, HostReview, ProxyHandle};
#[cfg(any(windows, test))]
use eawf_jail::windows::probe::{FolderKind, WorkFolder, one_per_drive};
use eawf_jail::windows::spawn::{KnownLimit, Started};
use eawf_layout::{Env, Instance, Repo, User};
use eawf_model::error::DomainError;
use eawf_model::error::ErrorCode;
use eawf_model::keys::{BatchKey, Digest, ProjectCode, RunKey, TaskKey};
use eawf_model::run::{RunBinding, RunExitClass, WorktreeDisposition};
use eawf_model::runtime_ops::{RunControl, RunControlKind};
use eawf_model::status::RunStatus;
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Denied, GuardJudge, Hello, HubAnswer, HubControl,
    HubToWorker, Judgement, Refusal, RefusalTier, Reply, SteerPriority, Verdict, WorkerToHub,
};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    self, BatchStepDone, Body, DispatchedRef, Driver, ErrorSide, LoginAuth, ObjectId, ReportedRef,
    RequestStamp, RunError, RunKind, RunLaunch, RunOpen, RunPhase, RunPhaseName, RunSession,
    RunStatusCause, RunStatusSet, WorkerHello,
};
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, ReadBuf,
};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::index::is_terminal;
use crate::jail::commit::{CommitError, GateJail, HOOK_LIMIT, Reported, commit_reported};
use crate::jail::egress::{self, Egress};
use crate::jail::gates::{self, GATE_LIMIT, GateError, GateSettings, Occupied, Proof};
use crate::jail::judge;
use crate::jail::record::{Decisions, REFUSAL_FILE};
use crate::jail::review::{Answered, REVIEW_LIMIT, Reviewer, Reviews, RunReviewer};
use crate::journal;
use crate::ops::dispatch::run_status;
use crate::ops::stalls::{Fired, StallWatch};
use crate::recovery::{self, Recovering};
use crate::registry::Identity;
use crate::repo_state::RepoState;
use crate::route::{Availability, Cause, Launch};
use crate::scheduler::batch::Loops;
use crate::scheduler::fix;
use crate::scheduler::queue::Scheduler;
use crate::server::Hub;
use crate::worker::cli::argv::{TurnKind, turn_limit};
use crate::worker::codex::turns::Turns;
use crate::worker::error_output::{self, ErrorOutput, Secrets};
use crate::worker::exit::{self, After, Ended, Exit, Observed, OomWatch, Stop};
use crate::worker::sdk_folder::SdkMissing;
use crate::worker::task_status::{self, RunMove};
use crate::worker::{claude_sdk, cli, codex, login, usage};

/// The folder of the hub home that holds one Run home per live Run.
const RUNS_DIR: &str = "runs";

/// The user configuration file's name in the instance's configuration
/// folder.
const USER_FILE: &str = "config.toml";

/// The actor of every record the supervisor writes.
const HUB_ACTOR: &str = "hub";

/// The digest of an empty projection: worker Runs get no rules or memory
/// projection yet, so `run.launch` records zero bytes and this digest.
const EMPTY_DIGEST: &str =
    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The message a steer without text sends.
const NUDGE: &str = "Continue with the Task, then end with your report.";

/// How long a worker has to exit after its input closes, by a cancel, after
/// its report or because it broke, before the hub kills it.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// How long the hub reads on after it killed a worker whose output another
/// process still holds open, for the lines already written.
const OUTPUT_DRAIN: Duration = Duration::from_secs(2);

/// How long one line to a worker may wait for the worker to read. It
/// covers a slow start, as the first line can fill the pipe.
const WRITE_GRACE: Duration = Duration::from_secs(60);

/// How often the hub looks whether a worker whose output ended has exited.
const EXIT_POLL: Duration = Duration::from_millis(20);

/// How long a cancel waits for the Run to end before it answers with the
/// status the Run has then.
const CANCEL_WAIT: Duration = Duration::from_secs(30);

/// The name of the socket the Run's egress proxy listens on, which
/// [`proxy_socket`] places; on macOS and Windows the proxy listens on a
/// loopback port and makes no file.
const PROXY_SOCKET: &str = "proxy.sock";

/// The name of the socket the egress proxy of the Run's gate jail listens
/// on, which [`proxy_socket`] places beside the Run's. The Run's own jail
/// does not show it.
const GATE_PROXY_SOCKET: &str = "gate-proxy.sock";

/// The home folder of the gate jail, in the Run home beside the worker's
/// private home. The Run's own jail does not show it.
pub(crate) const GATE_HOME: &str = "gate-home";

/// The gate jail's temporary folder and tool cache, in its home, so a hook
/// neither sees nor changes what a worker left in its own.
pub(crate) const GATE_FOLDERS: [&str; 2] = ["tmp", "cache"];

/// The relay program's name, shipped beside the hub.
#[cfg(target_os = "linux")]
const RELAY: &str = "eawf-jail-relay";

/// The memory a worker Run's process tree may use: 4 GiB.
pub(crate) const MEMORY_MAX_BYTES: u64 = 4 << 30;

/// The most processes a worker Run may hold.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const TASKS_MAX: u32 = 1024;

/// The process envelope of every worker Run: its memory and its tasks.
#[cfg(target_os = "linux")]
const LIMITS: eawf_jail::Limits = eawf_jail::Limits {
    memory_max_bytes: MEMORY_MAX_BYTES,
    tasks_max: TASKS_MAX,
};

/// The code of the error a Run whose Batch is not known records instead of
/// the commit of its reported paths.
const COMMIT_UNBATCHED: &str = "commit_unbatched";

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
    /// The hub's `PATH` leads to the Codex script npm installs on Windows
    /// and to no `codex.exe`. A container starts a program and no script,
    /// so the Run would not start.
    #[error(
        "driver_not_certified: {} is npm's script for Codex, which a Windows jail cannot start; put the folder of the codex.exe inside that npm package on the PATH the hub starts with, or install Codex as a program",
        shim.display()
    )]
    CodexScript {
        /// The script.
        shim: PathBuf,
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
    /// The operator's home folder: where the Codex login file is found, and
    /// where the Run's private home is mounted.
    pub operator_home: PathBuf,
    /// The file `eawf setup --claude-token` saves the one-year Claude token
    /// in. Each launch reads it, so a token saved while the hub runs is
    /// used by the next one.
    pub claude_token: PathBuf,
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
    /// The `sandbox-exec` a dispatch checks is installed, as a jailed Run
    /// starts through it.
    #[cfg(target_os = "macos")]
    pub sandbox_exec: PathBuf,
    /// The hub program, which a dispatch starts in a container of its own to
    /// check that this Windows runs the jail.
    #[cfg(windows)]
    pub eawfd: PathBuf,
    /// That check and what it found.
    #[cfg(any(windows, test))]
    pub(crate) containment: Containment,
    /// A limit that counts as not applied at each start, for tests.
    #[cfg(test)]
    pub(crate) forced_limit: Option<KnownLimit>,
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
    /// Held through each probe of a Claude Code version, as the probes share
    /// one scratch folder and the file at [`Workers::certifications`].
    pub(crate) certifying: tokio::sync::Mutex<()>,
    /// The Task worktrees gates run in, each for one call at a time.
    pub(crate) gated: Occupied,
    /// The Batch loops of the repositories.
    pub(crate) loops: Loops,
    /// The Tasks whose work recovery finishes, which no dispatch may take.
    pub(crate) recovering: Recovering,
    /// The live Runs, which each Run's [`LiveEntry`] shares.
    live: Arc<LiveRuns>,
}

/// What names a Run in a map of the whole hub: the project code of its
/// repository and its key, as each repository counts its own Run keys.
pub(crate) type HubRun = (String, String);

/// Returns what names the Run `run` of the repository `project` in a map of
/// the whole hub.
pub(crate) fn hub_run(project: &ProjectCode, run: &RunKey) -> HubRun {
    (project.as_str().to_owned(), run.as_str().to_owned())
}

/// The live Runs of one hub.
#[derive(Debug)]
struct LiveRuns {
    runs: Mutex<BTreeMap<HubRun, LiveRun>>,
    /// The size of `runs`, published at each change under its lock.
    count: watch::Sender<usize>,
}

impl LiveRuns {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<HubRun, LiveRun>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The hub's side of one live Run.
#[derive(Debug)]
struct LiveRun {
    /// Where the controls of the Run go.
    controls: mpsc::UnboundedSender<Control>,
    /// The Run's status as the supervisor last wrote it.
    status: watch::Receiver<RunStatus>,
    /// The controls sent, by idempotency key, with their request digest.
    sent: BTreeMap<String, Digest>,
    /// The Run whose call it reviews, for a reviewer Run.
    review_of: Option<RunKey>,
}

/// A control the supervisor passes to its worker.
#[derive(Debug)]
pub(crate) enum Control {
    /// A steer or an interrupt.
    Send(HubControl),
    /// A cancel, whose request the Run's ending record answers.
    Cancel(RequestStamp),
}

/// The channels a registered Run's supervisor is started with. The Run is
/// live as long as they are held.
#[derive(Debug)]
pub(crate) struct Channels {
    /// The controls sent to the Run and not acted on yet.
    pub controls: Controls,
    /// Where each move of the Run is published.
    pub status: watch::Sender<RunStatus>,
    /// The Run's entry among the live ones, which goes once the Run left
    /// everything else of the hub.
    pub entry: LiveEntry,
}

/// The entry of one Run among the live ones, which its drop removes,
/// however the Run's supervisor ends: a panic would leave an entry only an
/// explicit call removes, and the hub would never be idle again.
#[derive(Debug)]
pub(crate) struct LiveEntry {
    run: HubRun,
    live: Arc<LiveRuns>,
}

impl Drop for LiveEntry {
    fn drop(&mut self) {
        let mut runs = self.live.lock();
        runs.remove(&self.run);
        self.live.count.send_replace(runs.len());
    }
}

/// The controls sent to one Run, in the order sent. A cancel can be taken
/// before the others, so it acts while an earlier one still waits.
#[derive(Debug)]
pub(crate) struct Controls {
    sent: mpsc::UnboundedReceiver<Control>,
    /// The controls received while a cancel was looked for.
    held: VecDeque<Control>,
}

impl Controls {
    /// Waits for the next control; `None` once no more can come. Dropping
    /// the wait loses none.
    async fn next(&mut self) -> Option<Control> {
        match self.held.pop_front() {
            Some(control) => Some(control),
            None => self.sent.recv().await,
        }
    }

    /// Waits for a cancel and takes it; the other controls stay for
    /// [`Controls::next`]. Dropping the wait loses none.
    async fn cancelled(&mut self) -> RequestStamp {
        loop {
            if let Some(stamp) = self.take_cancel() {
                return stamp;
            }
            match self.sent.recv().await {
                Some(control) => self.held.push_back(control),
                None => std::future::pending().await,
            }
        }
    }

    /// Returns whether a cancel waits to be acted on.
    pub(crate) fn is_cancelled(&mut self) -> bool {
        self.cancel_at().is_some()
    }

    /// Takes the request of the first cancel that waits, if any.
    pub(crate) fn take_cancel(&mut self) -> Option<RequestStamp> {
        let at = self.cancel_at()?;
        match self.held.remove(at) {
            Some(Control::Cancel(stamp)) => Some(stamp),
            Some(Control::Send(_)) | None => None,
        }
    }

    /// Puts back the cancel `stamp`, which could not be acted on.
    pub(crate) fn hold_cancel(&mut self, stamp: RequestStamp) {
        self.held.push_front(Control::Cancel(stamp));
    }

    /// The place in `held` of the first cancel, once every control that
    /// arrived is held.
    fn cancel_at(&mut self) -> Option<usize> {
        while let Ok(control) = self.sent.try_recv() {
            self.held.push_back(control);
        }
        self.held
            .iter()
            .position(|control| matches!(control, Control::Cancel(_)))
    }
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

/// A control that reached a live Run and may still act.
#[derive(Debug)]
pub(crate) struct Sending {
    /// Whether it is a cancel, whose answer waits for the Run's end.
    cancel: bool,
    replayed: bool,
    status: watch::Receiver<RunStatus>,
}

impl Sending {
    /// Returns what the control reached: at once, or for a cancel once the
    /// Run has ended or [`CANCEL_WAIT`] ran out.
    pub(crate) async fn settled(mut self) -> Sent {
        if self.cancel {
            // A timeout answers the status the Run has then.
            let ended = self.status.wait_for(|now| is_terminal(*now));
            let _ = tokio::time::timeout(CANCEL_WAIT, ended).await;
        }
        let status = *self.status.borrow();
        Sent {
            status,
            replayed: self.replayed,
        }
    }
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
        #[cfg(windows)]
        let env = with_path(env);
        let roots = user.roots(&identity.instance);
        Self {
            claude_sdk: claude_sdk::Install::new(user, &env),
            instance: identity.instance.clone(),
            runs: identity.hub_home.join(RUNS_DIR),
            user_config: roots.config.join(USER_FILE),
            operator_home: user.home.clone(),
            claude_token: roots.claude_token,
            env,
            certified: vec![Provider::Claude, Provider::Codex],
            certifications: identity.hub_home.join(cli::certify::FILE),
            launcher: Launcher::Drivers,
            confinement: Confinement::Jail,
            #[cfg(target_os = "linux")]
            bwrap: PathBuf::from(eawf_jail::linux::BWRAP),
            #[cfg(target_os = "macos")]
            sandbox_exec: PathBuf::from(eawf_jail::macos::SANDBOX_EXEC),
            // With no executable named, the check has no program and fails.
            #[cfg(windows)]
            eawfd: std::env::current_exe().unwrap_or_default(),
            #[cfg(any(windows, test))]
            containment: Containment::new(),
            #[cfg(test)]
            forced_limit: None,
            // With no executable named, the empty path is never a file, so
            // a jailed Run ends naming the missing relay.
            #[cfg(target_os = "linux")]
            relay: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|folder| folder.join(RELAY)))
                .unwrap_or_default(),
            reviewer: Arc::new(RunReviewer),
            raising_login: tokio::sync::Mutex::new(()),
            certifying: tokio::sync::Mutex::new(()),
            gated: Occupied::default(),
            loops: Loops::default(),
            recovering: Recovering::default(),
            live: Arc::new(LiveRuns {
                runs: Mutex::new(BTreeMap::new()),
                count: watch::Sender::new(0),
            }),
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

    /// Resolves what a Run of `provider` on the login `auth` signs in with,
    /// from the saved Claude token or the operator's Codex login as they are
    /// now.
    ///
    /// # Errors
    ///
    /// Returns `login_missing`, naming what to do, when that login is not
    /// there or cannot be used.
    pub(crate) fn credential(
        &self,
        provider: Provider,
        auth: LoginAuth,
    ) -> Result<Credential, DomainError> {
        let family = match provider {
            Provider::Claude => Family::Claude,
            Provider::Codex => {
                login::codex_gate(auth, &self.env)?;
                Family::Codex
            }
        };
        let login = match auth {
            LoginAuth::Subscription => Login::Subscription,
            LoginAuth::ApiKey => Login::ApiKey,
        };
        let (home, token) = (&self.operator_home, &self.claude_token);
        Credential::resolve(family, login, &self.env, home, token).map_err(|error| DomainError {
            code: ErrorCode::LoginMissing,
            message: error.to_string(),
            entity_ref: None,
            guard: None,
            remediation: match error {
                CredentialError::ClaudeToken(_) => {
                    "make a token with claude setup-token, save it with eawf setup --claude-token, then dispatch again"
                }
                CredentialError::CodexLogin { .. } => {
                    "sign in with the provider's own program, then dispatch again"
                }
            }
            .to_owned(),
        })
    }

    /// Returns what this machine can launch now.
    pub(crate) fn availability(&self) -> Availability {
        Availability {
            certified: self.certified.clone(),
            ..Availability::default()
        }
    }

    /// Registers the QUEUED Run `run` of the repository `project`, so its
    /// controls queue until its supervisor reads them. The caller holds the
    /// repository's mutation guard since it wrote the Run or read that it
    /// did not end, so no cancel ends the Run in between.
    ///
    /// Returns the channels [`supervise`] takes; the Run is live until they
    /// drop.
    pub(crate) fn register(&self, run: &RunKey, project: &ProjectCode) -> Channels {
        self.registered(run, project, None)
    }

    /// [`Workers::register`] for the reviewer Run `run`, which reviews a
    /// call of the Run `of`.
    pub(crate) fn register_reviewer(
        &self,
        run: &RunKey,
        project: &ProjectCode,
        of: RunKey,
    ) -> Channels {
        self.registered(run, project, Some(of))
    }

    fn registered(
        &self,
        run: &RunKey,
        project: &ProjectCode,
        review_of: Option<RunKey>,
    ) -> Channels {
        let run = hub_run(project, run);
        let (send, sent) = mpsc::unbounded_channel();
        let (status, watched) = watch::channel(RunStatus::Queued);
        let mut live = self.live.lock();
        live.insert(
            run.clone(),
            LiveRun {
                controls: send,
                status: watched,
                sent: BTreeMap::new(),
                review_of,
            },
        );
        self.live.count.send_replace(live.len());
        drop(live);
        Channels {
            controls: Controls {
                sent,
                held: VecDeque::new(),
            },
            status,
            entry: LiveEntry {
                run,
                live: Arc::clone(&self.live),
            },
        }
    }

    /// Registers the Run `run` of `state`, which waits to start or to
    /// resume, as [`Workers::register`] does.
    ///
    /// Returns its channels; `None` when a cancel ended it meanwhile.
    ///
    /// # Errors
    ///
    /// Returns the store's refusal of the `run` stream.
    pub(crate) async fn register_waiting(
        &self,
        state: &RepoState,
        run: &RunKey,
    ) -> Result<Option<Channels>, StoreError> {
        let alone = state.mutating().await;
        let runs = state.load_runs_locked(&alone).await?;
        let ended = state
            .read(|index| run_status(index, run, runs))
            .is_some_and(is_terminal);
        Ok((!ended).then(|| self.register(run, state.project())))
    }

    /// Waits until no reviewer Run of the Run `run` of the repository
    /// `state` is live. Each was cancelled when the worker that asked for
    /// it ended, so one that is still live after [`CANCEL_WAIT`] is logged
    /// and left: it reads the worktree and cannot write there.
    async fn reviewers_ended(&self, state: &RepoState, run: &RunKey) {
        let project = state.project();
        let mut live = self.live_runs();
        let gone = async {
            // One that is being created is registered once this has the guard.
            drop(state.mutating().await);
            loop {
                live.mark_unchanged();
                let one_lives = self.live.lock().iter().any(|((of, _), live)| {
                    of == project.as_str() && live.review_of.as_ref() == Some(run)
                });
                if !one_lives || live.changed().await.is_err() {
                    return;
                }
            }
        };
        if tokio::time::timeout(CANCEL_WAIT, gone).await.is_err() {
            tracing::warn!(
                run = run.as_str(),
                "a reviewer Run of the ended Run is still live"
            );
        }
    }

    /// Returns the number of live Runs, which changes as Runs register and
    /// end; the idle exit waits for it to be zero.
    pub(crate) fn live_runs(&self) -> watch::Receiver<usize> {
        self.live.count.subscribe()
    }

    /// Returns whether the Run `run` of the repository `project` is live,
    /// which it stays past its ending record until its retry is written.
    pub(crate) fn is_live(&self, project: &ProjectCode, run: &RunKey) -> bool {
        self.live.lock().contains_key(&hub_run(project, run))
    }

    /// Sends `control`, requested as `stamp`, to the live Run `run` of the
    /// repository `project`.
    ///
    /// Returns what the answer waits for.
    ///
    /// # Errors
    ///
    /// Returns [`NotSent::NotLive`] when no live Run of `project` has the
    /// key and [`NotSent::Conflict`] when the request's key sent another
    /// control to the Run.
    pub(crate) fn send(
        &self,
        run: &RunKey,
        project: &ProjectCode,
        stamp: &RequestStamp,
        control: RunControl,
    ) -> Result<Sending, NotSent> {
        let cancel = control.kind() == RunControlKind::Cancel;
        let mut live = self.live.lock();
        let entry = live
            .get_mut(&hub_run(project, run))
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
            // The receiver is gone once the Run ended, and this entry goes
            // next.
            entry.controls.send(message).map_err(|_| NotSent::NotLive)?;
            entry
                .sent
                .insert(stamp.idempotency_key.clone(), stamp.digest.clone());
        }
        Ok(Sending {
            cancel,
            replayed,
            status: entry.status.clone(),
        })
    }

    /// Sends `control` as [`Workers::send`] does and waits for its answer:
    /// a cancel answers once the Run has ended, or after [`CANCEL_WAIT`]
    /// with the status it has then.
    ///
    /// # Errors
    ///
    /// As [`Workers::send`].
    pub(crate) async fn control(
        &self,
        run: &RunKey,
        project: &ProjectCode,
        stamp: &RequestStamp,
        control: RunControl,
    ) -> Result<Sent, NotSent> {
        Ok(self.send(run, project, stamp, control)?.settled().await)
    }

    /// The Run home of the Run `run` of the repository `project`.
    pub(crate) fn run_home(&self, project: &ProjectCode, run: &RunKey) -> PathBuf {
        self.runs.join(home_name(project, run))
    }

    /// Removes the Run home of the Run `run` of the repository `project`,
    /// whose worker is gone, and the folder of its proxy sockets when that
    /// is another one. A folder that was never made needs nothing, and one
    /// that cannot be removed is logged.
    pub(crate) async fn remove_run_home(&self, project: &ProjectCode, run: &RunKey) {
        let home = self.run_home(project, run);
        // The gate's name is the longer one, so its socket leaves the home
        // first.
        let short = proxy_socket(&home, GATE_PROXY_SOCKET)
            .parent()
            .filter(|folder| *folder != home)
            .map(Path::to_path_buf);
        for folder in std::iter::once(home).chain(short) {
            match removed(folder.clone()).await {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        project = project.as_str(),
                        run = run.as_str(),
                        folder = %folder.display(),
                        %error,
                        "a folder of the ended Run was not removed"
                    );
                }
                Ok(()) | Err(_) => {}
            }
        }
    }

    /// Removes the Run homes named by a Run key with no project, which an
    /// earlier build left: no Run reads one now. One that cannot be removed
    /// is logged.
    pub(crate) async fn remove_unnamed_homes(&self) {
        // Without the folder there is no home to remove.
        let Ok(mut homes) = tokio::fs::read_dir(&self.runs).await else {
            return;
        };
        while let Ok(Some(home)) = homes.next_entry().await {
            let name = home.file_name();
            if name
                .to_str()
                .is_some_and(|name| name.parse::<RunKey>().is_ok())
                && let Err(error) = removed(home.path()).await
            {
                tracing::warn!(home = ?name, %error, "an old Run home was not removed");
            }
        }
    }

    /// Moves the private home of the ended Run `from` of the repository
    /// `project`, which holds its provider session, to its retry Run `to`,
    /// and removes the rest of `from`'s Run home.
    ///
    /// Returns whether `to` has the home now; one that is gone, or that
    /// cannot be moved, leaves `to` no session to resume.
    async fn hand_over_home(&self, project: &ProjectCode, from: &RunKey, to: &RunKey) -> bool {
        let home = self.run_home(project, from).join(HOME_DIR);
        let taken = self.run_home(project, to);
        let moved = tokio::task::spawn_blocking(move || {
            // The worker had the folder to itself, so what stands there may
            // be a link now.
            if !std::fs::symlink_metadata(&home)?.is_dir() {
                return Err(std::io::ErrorKind::NotADirectory.into());
            }
            private_folders().create(&taken)?;
            std::fs::rename(&home, taken.join(HOME_DIR))
        })
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error)));
        self.remove_run_home(project, from).await;
        if let Err(error) = &moved {
            tracing::info!(run = to.as_str(), %error, "the retry Run starts a new session");
        }
        moved.is_ok()
    }
}

/// The name of the Run home of the Run `run` of the repository `project`:
/// `<PROJECT>-<RUN>`, as each repository counts its own Run keys.
fn home_name(project: &ProjectCode, run: &RunKey) -> String {
    format!("{project}-{run}")
}

/// The socket `name` an egress proxy of the Run with the Run home `home`
/// listens on: in the home, or in a short folder of the Run's own when its
/// path there is too long for a socket. No other system than Linux makes the
/// file.
fn proxy_socket(home: &Path, name: &str) -> PathBuf {
    if cfg!(target_os = "linux") {
        eawf_layout::run_socket(home, name)
    } else {
        home.join(name)
    }
}

/// The name of the private home folder in a Run home.
const HOME_DIR: &str = "home";

/// Removes `folder` with all it holds. A program of the Run or a hook can
/// have made a folder in it read-only, which keeps its files from being
/// removed, so each such folder is opened to its owner first. No link is
/// followed, also none that takes the place of a folder meanwhile, as a
/// process that outlived its Run may do; the folders above `folder` are the
/// hub's own.
///
/// # Errors
///
/// Returns the file system's first refusal.
fn remove_folder(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let (Some(parent), Some(name)) = (folder.parent(), folder.file_name()) {
        // The folders above are the hub's own, and the operator may have
        // moved them and left a link.
        let parent = parent.canonicalize()?;
        return eawf_platform::folder::Folder::open(&parent)?.remove_all(name);
    }
    std::fs::remove_dir_all(folder)
}

/// [`remove_folder`] off the runtime.
///
/// # Errors
///
/// As [`remove_folder`].
async fn removed(folder: PathBuf) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || remove_folder(&folder))
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error)))
}

/// Creates folders with their parents, readable by the hub's user only.
pub(crate) fn private_folders() -> DirBuilder {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// Returns `env` with its search path under the name `PATH`, by which every
/// lookup of a program reads it: Windows names the variable `Path` and tells
/// no case apart, while `env` does.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn with_path(mut env: HubEnv) -> HubEnv {
    let name = std::ffi::OsStr::new("PATH");
    if !env.contains_key(name)
        && let Some(path) = variable(&env, "PATH").map(ToOwned::to_owned)
    {
        env.insert(name.to_owned(), path);
    }
    env
}

/// Returns the value of `name` in `env`, whatever the case of its name.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn variable<'a>(env: &'a HubEnv, name: &str) -> Option<&'a std::ffi::OsStr> {
    env.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_os_str())
}

/// What checks that this Windows runs the jail on the drive of a folder,
/// given the hub program.
#[cfg(any(windows, test))]
type Probe = dyn Fn(&Path, &WorkFolder) -> Result<(), eawf_jail::LaunchError> + Send + Sync;

/// The check that this Windows runs the jail and what it found on each
/// drive, as Windows may hide one drive from a container and not another.
/// It is kept for this hub process only: a pass kept on disk would outlive
/// the Windows update that breaks it.
#[cfg(any(windows, test))]
pub(crate) struct Containment {
    probe: Arc<Probe>,
    /// The check of each drive letter.
    drives: Mutex<BTreeMap<char, Arc<DriveCheck>>>,
}

/// The check of one drive.
#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct DriveCheck {
    /// Held while a probe runs, so its other callers wait for that one.
    running: tokio::sync::Mutex<()>,
    found: Mutex<Found>,
}

/// What the probes of one drive found so far.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Default)]
struct Found {
    /// How many probes ended.
    ended: u64,
    /// The last one's refusal; `None` before the first.
    last: Option<Result<(), String>>,
}

#[cfg(any(windows, test))]
impl std::fmt::Debug for Containment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Containment")
            .field("drives", &self.drives)
            .finish_non_exhaustive()
    }
}

#[cfg(any(windows, test))]
impl Containment {
    #[cfg(windows)]
    fn new() -> Self {
        Self::probing(Arc::new(contained))
    }

    /// Off Windows no container is probed, so a test starts past the check
    /// of the drive [`on_drive`] gives its folders.
    #[cfg(not(windows))]
    fn new() -> Self {
        let passed = Self::probing(Arc::new(|_: &Path, _: &WorkFolder| Ok(())));
        passed.drive('C').found().last = Some(Ok(()));
        passed
    }

    /// Returns the check `probe` makes, not made yet.
    pub(crate) fn probing(probe: Arc<Probe>) -> Self {
        Self {
            probe,
            drives: Mutex::default(),
        }
    }

    /// Returns the check of the drive `letter`.
    fn drive(&self, letter: char) -> Arc<DriveCheck> {
        let mut drives = self.drives.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(drives.entry(letter).or_default())
    }

    /// Checks the drive of each of `folders` with the hub program `eawfd`,
    /// all at the same time, so that two drives take no longer than one.
    /// Each check goes on when the caller goes away, for the next caller to
    /// share.
    async fn check(&self, eawfd: &Path, folders: Vec<WorkFolder>) {
        let checks: Vec<_> = folders
            .into_iter()
            .map(|folder| {
                let drive = self.drive(folder.drive());
                tokio::spawn(drive.check(Arc::clone(&self.probe), eawfd.to_path_buf(), folder))
            })
            .collect();
        for check in checks {
            if let Err(error) = check.await {
                tracing::error!(%error, "a jail check did not finish");
            }
        }
    }

    /// Returns why no Run may start in the jail with a folder on the drive
    /// `letter`; `None` once a probe of it passed.
    fn refusal(&self, letter: char) -> Option<String> {
        match &self.drive(letter).found().last {
            Some(Ok(())) => None,
            Some(Err(refusal)) => Some(refusal.clone()),
            None => Some(format!(
                "jail_unavailable: the jail was not checked on drive {letter}: yet"
            )),
        }
    }
}

#[cfg(any(windows, test))]
impl DriveCheck {
    fn found(&self) -> std::sync::MutexGuard<'_, Found> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `probe` with the hub program `eawfd` on `folder`, on a thread
    /// that may block, unless a probe of the drive passed before. A caller
    /// that finds one running waits for what it finds. After a failure the
    /// next caller probes again, as an update may repair Windows.
    async fn check(self: Arc<Self>, probe: Arc<Probe>, eawfd: PathBuf, folder: WorkFolder) {
        let before = {
            let found = self.found();
            if matches!(found.last, Some(Ok(()))) {
                return;
            }
            found.ended
        };
        let _alone = self.running.lock().await;
        if self.found().ended != before {
            return;
        }
        let last = match tokio::task::spawn_blocking(move || probe(&eawfd, &folder)).await {
            Ok(probed) => probed.map_err(|error| error.to_string()),
            Err(error) => Err(format!(
                "jail_unavailable: the jail check did not finish: {error}"
            )),
        };
        *self.found() = Found {
            ended: before + 1,
            last: Some(last),
        };
    }
}

/// Returns a folder for each drive a Run of `repo` works on: that of its
/// Task worktrees, the git folder and the hub home. The drive of the hub
/// program is no matter, as no Run works there.
///
/// # Errors
///
/// Returns [`eawf_jail::LaunchError::JailUnavailable`] naming a folder that
/// is on no local drive or is a whole one.
#[cfg(any(windows, test))]
fn work_folders(workers: &Workers, repo: &Repo) -> Result<Vec<WorkFolder>, eawf_jail::LaunchError> {
    let home = workers.runs.parent().unwrap_or(&workers.runs);
    let found = eawf_jail::windows::probe::repo_folders(repo)
        .into_iter()
        .chain([(FolderKind::DataFolder, home.to_path_buf())]);
    one_per_drive(found.map(|(kind, path)| (kind, on_drive(&path)))).map_err(unfit)
}

/// Returns `path` with its links resolved, which names its drive.
#[cfg(windows)]
fn on_drive(path: &Path) -> PathBuf {
    resolved(path)
}

/// Off Windows a test's folders count as folders on `C:`, those in a folder
/// `drive-d` as folders on `D:`.
#[cfg(all(test, not(windows)))]
fn on_drive(path: &Path) -> PathBuf {
    let path = resolved(path);
    let second = path.components().any(|part| part.as_os_str() == "drive-d");
    format!("{}:{}", if second { 'D' } else { 'C' }, path.display()).into()
}

/// Checks that this Windows runs the jail on each drive a Run of `repo`
/// works on, which [`jail_checked`] then reads. It can take as long as a
/// container's start, so a caller holds no lock.
#[cfg(any(windows, test))]
pub(crate) async fn check_jail(workers: &Workers, repo: &Repo) {
    if workers.confinement != Confinement::Jail {
        return;
    }
    // A folder no container can be given is `jail_checked`'s to refuse.
    let Ok(folders) = work_folders(workers, repo) else {
        return;
    };
    #[cfg(windows)]
    let eawfd = &workers.eawfd;
    #[cfg(not(windows))]
    let eawfd = Path::new("");
    workers.containment.check(eawfd, folders).await;
}

/// Reads what [`check_jail`] found on the drives a Run of `repo` works on.
///
/// # Errors
///
/// Returns `jail_unavailable` with the refusal of the first drive that did
/// not pass.
#[cfg(any(windows, test))]
pub(crate) fn jail_checked(workers: &Workers, repo: &Repo) -> Result<(), DomainError> {
    if workers.confinement != Confinement::Jail {
        return Ok(());
    }
    let refusal = match work_folders(workers, repo) {
        Ok(folders) => folders
            .iter()
            .find_map(|folder| workers.containment.refusal(folder.drive())),
        Err(error) => Some(error.to_string()),
    };
    refusal.map_or(Ok(()), |message| {
        Err(DomainError {
            code: ErrorCode::JailUnavailable,
            message,
            entity_ref: None,
            guard: None,
            remediation: "read the jail row of eawf setup --plan, then dispatch again".to_owned(),
        })
    })
}

/// Checks that the main checkout of `repo` does not hold the home of the
/// operator of `workers`. The jail shows the checkout after it hides the
/// home, so it would show all of it, whatever the provider.
///
/// # Errors
///
/// Returns `jail_unavailable` when the checkout is the home or a folder
/// above it, links resolved.
pub(crate) fn checkout_checked(workers: &Workers, repo: &Repo) -> Result<(), DomainError> {
    let main = &repo.main_root;
    if !holds(main, &workers.operator_home) {
        return Ok(());
    }
    Err(DomainError {
        code: ErrorCode::JailUnavailable,
        message: format!(
            "jail_unavailable: the repository's main checkout {} is or holds your home folder, so a worker could read your logins and keys; register a repository in a folder of its own",
            main.display()
        ),
        entity_ref: None,
        guard: None,
        remediation: "register a repository in a folder of its own, then dispatch again".to_owned(),
    })
}

/// Starts the hub program `eawfd` in a container of its own, where it
/// resolves `folder`.
///
/// # Errors
///
/// Returns [`eawf_jail::LaunchError::JailUnavailable`] naming the step that
/// failed and its fix.
#[cfg(windows)]
fn contained(eawfd: &Path, folder: &WorkFolder) -> Result<(), eawf_jail::LaunchError> {
    use eawf_jail::windows::probe::{admit, backend_status};
    use eawf_jail::windows::request::PolicyPath;
    use eawf_jail::windows::spawn::Mxc;

    let eawfd = PolicyPath::from_host(&resolved(eawfd)).map_err(unfit)?;
    admit(&backend_status(&Mxc, &eawfd, std::slice::from_ref(folder)))
}

/// The refusal of a Run whose container request `error` keeps from being
/// rendered.
#[cfg(any(windows, test))]
#[expect(clippy::needless_pass_by_value, reason = "maps an error by value")]
fn unfit(error: eawf_jail::windows::request::RequestError) -> eawf_jail::LaunchError {
    eawf_jail::LaunchError::JailUnavailable {
        backend: eawf_jail::Backend::Mxc,
        reason: error.to_string(),
    }
}

/// Returns the first `codex.cmd` in an absolute folder of the `PATH` of
/// `env`: the script npm installs in place of a program.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn codex_script(env: &HubEnv) -> Option<PathBuf> {
    env.get(std::ffi::OsStr::new("PATH"))
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join("codex.cmd"))
        .find(|path| path.is_file())
}

/// Returns the program that starts a worker of the route `route` with
/// `workers`' launcher: the jail's back end is checked first, a Claude
/// launch passes the login gate on `auth`, then the driver `driver` picks.
/// On Windows [`jail_checked`] decides on the back end before it.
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
    #[cfg(target_os = "macos")]
    if workers.confinement == Confinement::Jail && !workers.sandbox_exec.is_file() {
        return Err(DomainError {
            code: ErrorCode::JailUnavailable,
            message: format!(
                "jail_unavailable: {} is not installed",
                workers.sandbox_exec.display()
            ),
            entity_ref: None,
            guard: None,
            remediation: "repair macOS, which ships sandbox-exec, then dispatch again".to_owned(),
        });
    }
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
    // The route may fall back, and its answer then names no reason.
    #[cfg(windows)]
    let prepared = match (prepared, route.provider) {
        (Err(NotLaunchable::Driver(driver)), Provider::Codex) => Err(codex_script(&workers.env)
            .map_or(NotLaunchable::Driver(driver), |shim| {
                let script = NotLaunchable::CodexScript { shim };
                tracing::warn!(%script, "the driver starts no worker");
                script
            })),
        (prepared, _) => prepared,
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
    let own = Path::new(&program.program);
    program
        .folders
        .iter()
        .map(PathBuf::as_path)
        .chain(own.parent().filter(|_| own.is_absolute()))
        .find(|folder| holds(folder, home))
        .map(Path::to_path_buf)
}

/// Returns whether `folder` is `home` or a folder above it, links resolved.
fn holds(folder: &Path, home: &Path) -> bool {
    lies_in(&resolved(home), &resolved(folder))
}

/// Returns whether `path` is `folder` or lies in it, links resolved in both.
fn lies_in(path: &Path, folder: &Path) -> bool {
    if cfg!(windows) {
        eawf_jail::windows::request::holds(folder, path)
    } else {
        path.starts_with(folder)
    }
}

/// Returns `path` with its links resolved; `path` itself when it does not
/// exist. On Windows a path on a drive starts with the drive's letter, as
/// programs and the jail's policy take no `\\?\` form.
fn resolved(path: &Path) -> PathBuf {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    let path = eawf_jail::windows::request::PolicyPath::from_host(&path)
        .map_or(path, |plain| PathBuf::from(plain.as_str()));
    path
}

/// Returns the path the hub made `path` at: its name in its folder, that
/// folder's links resolved. A link at `path` itself is not followed, as a
/// Run can write there and not in the folder above.
fn placed(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(above), Some(name)) => resolved(above).join(name),
        _ => path.to_path_buf(),
    }
}

/// Returns `folder`, which the hub made for a Run to write, as [`placed`].
///
/// # Errors
///
/// Returns [`eawf_jail::LaunchError::JailUnavailable`] when a link, a
/// junction or no folder at all stands there: an earlier worker put it in
/// place, and a jail that followed it would open its target to the next.
fn own_folder(folder: &Path) -> Result<PathBuf, eawf_jail::LaunchError> {
    let own = placed(folder);
    let kept = std::fs::symlink_metadata(&own).is_ok_and(|found| found.is_dir())
        && std::fs::canonicalize(&own).is_ok()
        && is_named(&resolved(&own), &own);
    if kept {
        return Ok(own);
    }
    Err(eawf_jail::LaunchError::JailUnavailable {
        backend: eawf_jail::Backend::for_host(),
        reason: format!(
            "{} is no longer the folder the hub made for the Run, so no worker starts on it",
            own.display()
        ),
    })
}

/// The folders one launch of a Run may write, each checked to be the one
/// the hub made. A jail is rendered from these alone, so each launch checks
/// them again, after a hub restart too.
///
/// The worktree and its git folder keep the names of the [`TaskWorktree`],
/// as the worker is told to work there: under another name the jail may not
/// show the folder.
#[derive(Debug)]
struct Writable {
    home: PathBuf,
    tmp: PathBuf,
    cache: PathBuf,
    worktree: PathBuf,
    git_admin: PathBuf,
}

impl Writable {
    /// Checks the Run home `folders` and the Task worktree `tree`.
    ///
    /// # Errors
    ///
    /// Returns the refusal of the first folder that is not the hub's own.
    fn of(folders: &RunFolders, tree: &TaskWorktree) -> Result<Self, eawf_jail::LaunchError> {
        for folder in [&folders.dir, &tree.path, &tree.git_dir] {
            own_folder(folder)?;
        }
        let checked = Self {
            home: own_folder(&folders.home)?,
            tmp: own_folder(&folders.tmp)?,
            cache: own_folder(&folders.cache)?,
            worktree: tree.path.clone(),
            git_admin: tree.git_dir.clone(),
        };
        #[cfg(windows)]
        for folder in APP_DATA {
            let folder = checked.home.join(folder);
            if std::fs::symlink_metadata(&folder).is_ok() {
                own_folder(&folder)?;
            }
        }
        Ok(checked)
    }
}

/// The Run's APPDATA and LOCALAPPDATA in its private home, below the folder
/// that holds both.
#[cfg(windows)]
const APP_DATA: [&str; 3] = ["AppData", r"AppData\Roaming", r"AppData\Local"];

/// Creates the file `name` in the private home `home` for the hub to write,
/// in place of what an earlier worker of the Run left there: it may be a
/// link, which is removed and never followed, also when one appears again in
/// between.
///
/// # Errors
///
/// Returns the error of removing what stands there, such as a folder, or of
/// creating the file.
pub(crate) fn fresh_file(home: &Path, name: &str) -> std::io::Result<std::fs::File> {
    let path = home.join(name);
    let removed = std::fs::remove_file(&path);
    // Windows removes a link to a folder as a folder.
    #[cfg(windows)]
    let removed = match std::fs::symlink_metadata(&path) {
        Ok(found) if found.is_symlink() => std::fs::remove_dir(&path),
        _ => removed,
    };
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    eawf_layout::private_file_options()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Everything a dispatch resolved for one Run before its supervisor
/// starts.
#[derive(Debug)]
pub(crate) struct Start {
    /// The Run.
    pub run: RunKey,
    /// The Task it works for.
    pub task: TaskKey,
    /// The Batch the Run was created for, named by the commit of its report
    /// and its journalled steps; `None` when its Task had none then, which
    /// leaves the report uncommitted, and for a reviewer Run.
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
    /// The `origin` host and granted hosts of the Run's egress proxy.
    pub egress: Egress,
    /// What the Run starts.
    pub program: WorkerProgram,
    /// The first message of a new session: the packet of the Task, or the
    /// whole prompt of a reviewer Run.
    pub prompt: String,
    /// The tokens the Run may use before the hub stops it for its salvage
    /// turn; `None` means no cap.
    pub token_cap: Option<u64>,
    /// The provider session an interrupted Run resumes under its own key
    /// after a hub restart; `None` for a Run that starts new.
    pub resume: Option<String>,
    /// Whether the interrupted Run it resumes has its `known_limit` row.
    pub limited: bool,
    /// The provider session id of the `run.open` a hub wrote before it
    /// stopped, for a Run it had not started; `None` for a Run that writes
    /// its own.
    pub opened: Option<String>,
    /// The Run this one retries; `None` for a first dispatch.
    pub retry_of: Option<Retry>,
    /// Whether every process of the Task's earlier Runs is known to be gone.
    /// A retry takes it over, as the end of this Run's worker says nothing of
    /// a process that an earlier hub left.
    pub gone: bool,
    /// What a reviewer Run is started for; `None` for a Run that does the
    /// work of its Task.
    pub review: Option<Review>,
}

/// The review a reviewer Run is started for, or the audit an auditor Run is.
/// It reads a worktree others work or worked in, so it gets nothing that
/// follows the end of other Runs: no salvage turn, no commit and no retry.
#[derive(Debug)]
pub(crate) struct Review {
    /// The Run whose call it reviews, or the last Run of the Task an auditor
    /// is bound to.
    pub of: RunKey,
    /// The worktree an auditor reads, which whoever asked made and removes;
    /// `None` for a reviewer, which reads that of its Task.
    pub tree: Option<TaskWorktree>,
    /// Set once its worker said hello.
    pub greeted: Arc<OnceLock<()>>,
    /// Whether an auditor was routed on a login that is rate limited, as no
    /// other is free sooner, and so waits for it.
    pub waits: bool,
    /// Set when the Run failed for its login, before `summary` drops.
    pub lost: Arc<OnceLock<LoginLost>>,
    /// Takes the summary of its report once it ended COMPLETED, and `None`
    /// once it ran and ended with no valid report, for an auditor one with
    /// another verdict than `pass` too. It drops unused when the
    /// Run could not decide: it never started, was cancelled, or its login
    /// took no more work.
    pub summary: oneshot::Sender<Option<String>>,
}

/// How the login of a Run kept it from its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoginLost {
    /// It is rate limited, which a pause of the login holds.
    Limited,
    /// It is missing, expired or another one than the settings name.
    Gone(String),
}

impl LoginLost {
    /// Reads `ending`; `None` for one that has another cause.
    fn of(ending: &Ending) -> Option<Self> {
        let said = ending.error.as_ref();
        let text = || said.map_or_else(String::new, |(_, message)| message.clone());
        match ending.exit_class {
            Some(RunExitClass::RateLimited) => Some(Self::Limited),
            Some(RunExitClass::LoginExpired | RunExitClass::AuthMismatch) => {
                Some(Self::Gone(text()))
            }
            _ => said
                .is_some_and(|(code, _)| code == ErrorCode::LoginMissing.as_str())
                .then(|| Self::Gone(text())),
        }
    }
}

impl Review {
    /// Returns whether this is the audit of a Batch, which has a worktree of
    /// its own, and not the review of one call.
    pub(crate) const fn is_audit(&self) -> bool {
        self.tree.is_some()
    }
}

impl Start {
    /// Returns whether the Run goes on with a provider session, or named
    /// one in its opening, which only the provider that holds it can take.
    pub(crate) fn holds_session(&self) -> bool {
        self.resume.is_some()
            || self.opened.is_some()
            || self
                .retry_of
                .as_ref()
                .is_some_and(|retry| retry.left.session.is_some())
    }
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
    /// The last lines of the worker's error output, cleared of secrets, when
    /// the Run did not complete and it printed any.
    error_output: Option<String>,
    /// Whether the hub refused to commit the reported work.
    commit_refused: bool,
    /// Whether every gate of the Task passed on the committed work; `None`
    /// for work that was not committed, and false too when the gates could
    /// not be run.
    proved: Option<bool>,
}

impl Ending {
    /// What the ending means for the Run's Task, when `retries` says whether
    /// a retry follows; `None` when the Task stays as it is, as one without a
    /// Batch does.
    fn task_move(&self, retries: bool) -> Option<RunMove> {
        match self.status {
            RunStatus::Cancelled => Some(RunMove::Cancelled),
            RunStatus::Failed => (!retries).then_some(RunMove::Failed),
            RunStatus::Completed => {
                let done = self.report.as_ref().is_some_and(delivers) && !self.commit_refused;
                match self.proved {
                    Some(true) if done => Some(RunMove::Proved),
                    None if done => None,
                    Some(_) | None => Some(RunMove::Failed),
                }
            }
            RunStatus::Queued
            | RunStatus::Running
            | RunStatus::Suspended
            | RunStatus::Interrupted => None,
        }
    }

    /// A Run that failed before or at its launch, with the error `code`.
    fn refused(code: &str, message: String) -> Self {
        Self {
            status: RunStatus::Failed,
            exit_class: None,
            salvaged: false,
            request: None,
            error: Some((code.to_owned(), message)),
            report: None,
            error_output: None,
            commit_refused: false,
            proved: None,
        }
    }

    /// Makes it the ending of a Run the cancel `request` ended after its
    /// worker had reported.
    fn cancel(&mut self, request: RequestStamp) {
        let settled = exit::settle(Some(RunExitClass::Cancelled));
        self.status = settled.status;
        self.exit_class = settled.exit_class;
        self.salvaged = settled.salvaged;
        self.request = Some(request);
    }

    /// A Run the cancel `request` ended before its worker started.
    fn cancelled(request: RequestStamp) -> Self {
        let settled = exit::settle(Some(RunExitClass::Cancelled));
        Self {
            status: settled.status,
            exit_class: settled.exit_class,
            salvaged: settled.salvaged,
            request: Some(request),
            error: None,
            report: None,
            error_output: None,
            commit_refused: false,
            proved: None,
        }
    }
}

/// The verdict `verdict` of a worker as a step of its Batch holds it.
pub(crate) const fn stored_verdict(verdict: Verdict) -> record::Verdict {
    match verdict {
        Verdict::Pass => record::Verdict::Pass,
        Verdict::PassWithFollowups => record::Verdict::PassWithFollowups,
        Verdict::Fail => record::Verdict::Fail,
        Verdict::Blocked => record::Verdict::Blocked,
    }
}

/// Whether `report` says the Task's work is done.
pub(crate) const fn delivers(report: &AgentReport) -> bool {
    match report.verdict {
        Verdict::Pass | Verdict::PassWithFollowups => true,
        Verdict::Fail | Verdict::Blocked => false,
    }
}

/// What a retry Run takes over from the Run it retries.
#[derive(Debug)]
pub(crate) struct Retry {
    /// The Run it retries.
    pub of: RunKey,
    /// How that Run ended.
    pub class: RunExitClass,
    /// What its last worker left; with no session the retry starts a fresh
    /// one.
    pub left: Left,
}

/// What a Run's last worker left for the Run that may follow.
#[derive(Debug, Clone, Default)]
pub(crate) struct Left {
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
    /// The message that goes on with `session_id`, a session an earlier
    /// worker began; `None` starts that session with the Task packet.
    resume_prompt: Option<String>,
    /// The provider session id its Run contract names.
    session_id: String,
    /// Whether it is a salvage turn: tools off and no token cap.
    salvage: bool,
    /// The provider session already recorded for the Run.
    session: Option<String>,
}

impl Turn {
    /// How a Claude worker opens its session for this turn.
    const fn kind(&self) -> TurnKind {
        match (self.salvage, self.resume_prompt.is_some()) {
            (true, _) => TurnKind::Salvage,
            (false, true) => TurnKind::Resumed,
            (false, false) => TurnKind::Fresh,
        }
    }
}

/// The folders of one Run home, `<hub home>/runs/<PROJECT>-<RUN>/`.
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
    /// Creates the Run home of the Run `run` of the repository `project`
    /// under `runs`, readable by the hub's user only. On macOS and Windows the folders are named with links
    /// resolved, as the jail matches resolved paths and the Run's
    /// environment and settings name the same folders.
    fn create(runs: &Path, project: &ProjectCode, run: &RunKey) -> std::io::Result<Self> {
        #[cfg(not(target_os = "linux"))]
        let runs = {
            std::fs::create_dir_all(runs)?;
            &resolved(runs)
        };
        let dir = runs.join(home_name(project, run));
        let folders = Self {
            home: dir.join(HOME_DIR),
            tmp: dir.join("tmp"),
            out: dir.join("out"),
            cache: dir.join("cache"),
            dir,
        };
        let builder = private_folders();
        for folder in [&folders.home, &folders.tmp, &folders.out, &folders.cache] {
            builder.create(folder)?;
        }
        // A Run resumed after a restart has its folders, and a worker may
        // have put a junction in place of one; the launch then refuses it.
        #[cfg(windows)]
        for folder in APP_DATA {
            if own_folder(&folders.home).is_err() {
                break;
            }
            let folder = folders.home.join(folder);
            if std::fs::symlink_metadata(&folder).is_err() {
                builder.create(&folder)?;
            } else if own_folder(&folder).is_err() {
                break;
            }
        }
        Ok(folders)
    }
}

/// Writes the Run's records in order through its repository's writer.
struct Recorder<'a> {
    state: &'a RepoState,
    run: &'a RunKey,
    /// Whether the Run has its `known_limit` row.
    limited: AtomicBool,
}

impl Recorder<'_> {
    /// Writes `body` and waits for its acknowledgement. A store failure is
    /// logged: the Run goes on, as its worker cannot be told.
    ///
    /// Returns whether the record was written.
    async fn write(&self, body: Body) -> bool {
        let written = match self.state.submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body,
        }) {
            Ok(acknowledgement) => acknowledgement.await.map(drop),
            Err(error) => Err(error),
        };
        if let Err(error) = &written {
            tracing::error!(run = self.run.as_str(), %error, "a Run record was not written");
        }
        written.is_ok()
    }

    /// Writes the Run's move to `status` and then its Task's `moved` under
    /// one hold of the repository's mutation guard, so no transition decides
    /// on the statuses they replace. The Task stays when the Run's move was
    /// not written, so a restart finds both as they were and takes up both.
    async fn status(&self, status: RunStatus, ending: Option<&Ending>, moved: Option<RunMove>) {
        let alone = self.state.mutating().await;
        let mut set = RunStatusSet::moved(
            self.run.clone(),
            status,
            ending.and_then(|ending| ending.request.clone()),
        );
        set.exit_class = ending.and_then(|ending| ending.exit_class);
        set.salvaged = ending.is_some_and(|ending| ending.salvaged);
        let written = self.write(Body::RunStatus(set)).await;
        if let Some(moved) = moved.filter(|_| written) {
            self.task(&alone, moved).await;
        }
    }

    /// Moves the Run's Task as `moved` says, under the guard `alone`; a store
    /// failure is logged, as one of [`Recorder::write`] is.
    async fn task(&self, alone: &tokio::sync::MutexGuard<'_, ()>, moved: RunMove) {
        if let Err(error) = task_status::follow(self.state, alone, self.run, moved).await {
            tracing::error!(run = self.run.as_str(), %error, "the status of the Run's Task was not written");
        }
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

    /// Writes `text`, the end of the worker's error output cleared of
    /// secrets, in as many rows as it takes.
    async fn error_output(&self, text: &str) {
        for message in error_output::messages(text) {
            self.write(Body::RunError(RunError {
                run: self.run.clone(),
                code: error_output::CODE.to_owned(),
                class: ErrorSide::Worker,
                message,
                diagnostic_ref: None,
            }))
            .await;
        }
    }

    /// Writes the one row of the Run that names `limit`, a limit the jail
    /// could not put on its worker, which works on; nothing without one or
    /// for a later worker of the Run.
    async fn known_limit(&self, limit: Option<&KnownLimit>) {
        if let Some(limit) = limit
            && !self.limited.swap(true, Ordering::Relaxed)
        {
            self.error("known_limit".to_owned(), limit.message()).await;
        }
    }
}

/// Supervises the Run `start` describes, of the repository `state`, from
/// its opening records until its worker is gone, then removes its Run
/// home, gives back its slot in `hub`'s scheduler and writes its ending. A
/// retry Run that resumes the session of the Run it retries takes over the
/// private home the session lives in, and starts a new one when that home
/// is gone.
/// `controls` and `status` are those [`Workers::register`] gave for the Run,
/// whose entry among the live ones the caller holds until this returns.
///
/// Returns the start of the retry Run an infrastructure ending gets, once,
/// with its channels, for the admission queue, but for a reviewer Run, whose
/// summary goes to who asked for the review; the retry is QUEUED, and
/// admission on its login is paused when that ended it. A retry that ends
/// on infrastructure too files one notice in place of a second retry.
pub(crate) async fn supervise(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    mut start: Start,
    controls: Controls,
    status: &watch::Sender<RunStatus>,
) -> Option<(Start, Channels)> {
    // What the Run comes to is for the loop of its Batch.
    hub.workers.loops.follow(state);
    if let Some(retry) = &mut start.retry_of {
        // The login may have changed while the retry waited for admission.
        let provider = start.route.provider;
        retry.left.session = retry.left.resumable(&hub.workers, state, provider);
        // A session that is not resumed does not stay in the home of the new
        // one, which may take its id.
        if retry.left.session.is_none() && start.resume.is_none() {
            hub.workers
                .remove_run_home(state.project(), &start.run)
                .await;
        }
        // A new session opens with the packet, which names what the failed
        // Run left. Codex resumes no session.
        if start.resume.is_none() && (retry.left.session.is_none() || provider == Provider::Codex) {
            match crate::ops::dispatch::task_packet(hub, state, &start).await {
                Ok(packet) => start.prompt = packet,
                Err(refusal) => {
                    tracing::error!(
                        run = start.run.as_str(),
                        ?refusal,
                        "the retry Run gets the packet of the failed Run"
                    );
                }
            }
        }
    }
    let launched = SystemTime::now();
    let (ending, mut left) = supervise_run(hub, state, &start, controls, status).await;
    if let Some(review) = start.review {
        // A call is not held up for a worker that never spoke; an audit gets
        // one more Run for it.
        let is_audit = review.is_audit();
        let spoke = left.auth.is_some() || is_audit;
        if let Some(lost) = LoginLost::of(&ending) {
            let _ = review.lost.set(lost);
        }
        let ran = spoke && gave_up(ending.exit_class);
        let report = ending
            .report
            .filter(|_| ending.status == RunStatus::Completed);
        // An auditor is told to end with `pass`, whatever it found, so what
        // comes with another verdict is not what it was asked for.
        let (is_odd, summary) = match report {
            Some(report) if is_audit && report.verdict != Verdict::Pass => (true, None),
            report => (false, report.map(|report| report.summary)),
        };
        if summary.is_some() || ran || is_odd {
            // The Run that asked may have ended meanwhile.
            let _ = review.summary.send(summary);
        }
        return None;
    }
    let class = ending.exit_class;
    let ended = start.run.clone();
    let retried = start.retry_of.as_ref();
    match exit::after(class, retried.map(|retry| (&retry.of, retry.class))) {
        After::Done => None,
        After::GiveUp { first, second } => {
            if let Err(error) = exit::give_up(
                state,
                &start.task,
                &first,
                (&ended, second),
                MEMORY_MAX_BYTES,
            )
            .await
            {
                tracing::error!(run = ended.as_str(), %error, "the dispatch failure notice was not filed");
            }
            None
        }
        After::Retry(class) => {
            // What was decided about the Task since the Run began stands.
            let opened = match crate::recovery::in_work(state, &start.task).await {
                Ok(true) => {
                    // The retry is written before the pause, which may take a
                    // while: a hub that stops meanwhile finds it at the next
                    // start.
                    let alone = state.mutating().await;
                    exit::open_retry(state, &alone, &start.task, &ended).await
                }
                Ok(false) => {
                    hub.workers.remove_run_home(state.project(), &ended).await;
                    return None;
                }
                Err(error) => Err(error.to_string()),
            };
            let run = match opened {
                Ok(run) => run,
                Err(error) => {
                    tracing::error!(run = ended.as_str(), %error, "the retry Run was not written");
                    crate::recovery::not_retried(state, &start.task, &ended, &error).await;
                    hub.workers.remove_run_home(state.project(), &ended).await;
                    return None;
                }
            };
            let channels = match hub.workers.register_waiting(state, &run).await {
                Ok(channels) => channels,
                Err(error) => {
                    tracing::error!(run = run.as_str(), %error, "the retry Run stays queued until the hub restarts");
                    None
                }
            };
            let Some(channels) = channels else {
                hub.workers.remove_run_home(state.project(), &ended).await;
                return None;
            };
            let project = state.project();
            if !hub.workers.hand_over_home(project, &ended, &run).await {
                left.session = None;
            }
            // A login that expired in a Run launched before the last token
            // is not the one the retry gets.
            if !crate::scheduler::login::signed_in_since(hub, start.auth, launched) {
                crate::scheduler::login::before_retry(hub, state, &start, class).await;
            }
            let retry = Retry {
                of: ended,
                class,
                left,
            };
            let start = Start {
                run,
                resume: None,
                limited: false,
                opened: None,
                retry_of: Some(retry),
                ..start
            };
            Some((start, channels))
        }
    }
}

/// Whether a reviewer Run that said hello and ended with `class` had its turn
/// and gave no valid report, and was not kept from it by its login or a
/// cancel. A crash is its own: what it read may have caused it.
const fn gave_up(class: Option<RunExitClass>) -> bool {
    match class {
        Some(
            RunExitClass::NoReport
            | RunExitClass::Crash
            | RunExitClass::Oom
            | RunExitClass::TurnCap
            | RunExitClass::BudgetCap
            | RunExitClass::SchemaRetry
            | RunExitClass::ProtocolViolation,
        ) => true,
        Some(
            RunExitClass::RateLimited
            | RunExitClass::LoginExpired
            | RunExitClass::HubRestart
            | RunExitClass::AuthMismatch
            | RunExitClass::Cancelled,
        )
        | None => false,
    }
}

/// Supervises one Run of `start` with the `controls` and the `status` of its
/// registration.
///
/// Returns the Run's ending and what its last worker left.
async fn supervise_run(
    hub: &Arc<Hub>,
    state: &Arc<RepoState>,
    start: &Start,
    mut controls: Controls,
    status: &watch::Sender<RunStatus>,
) -> (Ending, Left) {
    let retry = start.retry_of.as_ref();
    let recorder = Recorder {
        state,
        run: &start.run,
        limited: AtomicBool::new(start.limited),
    };
    let folders = RunFolders::create(&hub.workers.runs, state.project(), &start.run);
    let session = start
        .resume
        .clone()
        .or_else(|| start.opened.clone())
        .or_else(|| retry.and_then(|retry| retry.left.session.clone()))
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
                    let reviews = Arc::new(Reviews::new(
                        Arc::clone(hub),
                        Arc::clone(state),
                        (start.run.clone(), start.task.clone()),
                        start.profile,
                        start
                            .review
                            .is_none()
                            .then(|| Arc::clone(&hub.workers.reviewer)),
                    ));
                    match serve_proxy(start, folders, &decisions, &reviews) {
                        Err(message) => (
                            Ending::refused("jail_unavailable", message),
                            Left::default(),
                        ),
                        Ok(proxy) => {
                            let run = RunContext {
                                workers: &hub.workers,
                                state,
                                recorder: &recorder,
                                start,
                                folders,
                                decisions: &decisions,
                                scheduler: &hub.scheduler,
                                reviews: &reviews,
                                head: OnceLock::new(),
                                #[cfg(not(target_os = "linux"))]
                                proxy_port: loopback_port(&proxy),
                            };
                            let worked = work(&run, launch, retry, &session, &mut controls).await;
                            // Also of a Run whose worker never started, so
                            // no connection waits on for a review.
                            reviews.end();
                            // The Run's worker and its gate are gone; its
                            // folder goes next. On macOS a process that
                            // left the worker's group may live on, and its
                            // jail still opens this proxy's port, which the
                            // system may give to another Run's proxy or
                            // to a local service.
                            proxy.stop();
                            worked
                        }
                    }
                }
            }
        }
    };
    // A reviewer Run reads the worktree, so who sees this Run ended finds it
    // free.
    hub.workers.reviewers_ended(state, &start.run).await;
    // The worker is gone, so its home goes before the ending is written: a
    // reader that sees the ending sees no Run home, unless a retry Run
    // takes over the session in it.
    let retried = retry.map(|retry| (&retry.of, retry.class));
    let retries = start.review.is_none()
        && matches!(exit::after(ending.exit_class, retried), After::Retry(_));
    let kept = retries
        && left
            .resumable(&hub.workers, state, start.route.provider)
            .is_some();
    if !kept {
        hub.workers
            .remove_run_home(state.project(), &start.run)
            .await;
    }
    // So does its slot: the queue lists no Run whose ending is written.
    hub.scheduler.end(state.project(), &start.run);
    if let Some((code, message)) = ending.error.clone() {
        recorder.error(code, message).await;
    }
    if let Some(text) = &ending.error_output {
        recorder.error_output(text).await;
    }
    recorder
        .status(ending.status, Some(&ending), ending.task_move(retries))
        .await;
    status.send_replace(ending.status);
    (ending, left)
}

/// Writes `run.open` with the provider session id `session`, `run.launch`
/// and the move of the Run and its Task to RUNNING with phase `admitted`. A
/// retry Run names the
/// Run it retries; a Run an earlier hub opened writes no second
/// `run.open`, and the move to RUNNING of a resumed one names the resume
/// and keeps the worktree.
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
    if start.resume.is_none() && start.opened.is_none() {
        recorder
            .write(Body::RunOpen(Box::new(RunOpen {
                run: start.run.clone(),
                kind: RunKind::Worker,
                provider,
                harness: None,
                session_ref: session.to_owned(),
                task_key: Some(start.task.clone()),
                job_key: None,
                parent_run: start.review.as_ref().map(|review| review.of.clone()),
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
        let alone = recorder.state.mutating().await;
        let mut set = RunStatusSet::moved(start.run.clone(), RunStatus::Running, None);
        set.cause = Some(RunStatusCause::Resume);
        set.worktree_disposition = Some(WorktreeDisposition::Keep);
        recorder.write(Body::RunStatus(set)).await;
        recorder.task(&alone, RunMove::Started).await;
    } else {
        recorder
            .status(RunStatus::Running, None, Some(RunMove::Started))
            .await;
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
    /// The commit the Task's worktree was at before the Run's first worker,
    /// and whether it held changes then, set for a Task with a Batch.
    head: OnceLock<(ObjectId, bool)>,
    /// The loopback port the Run's egress proxy listens on.
    #[cfg(not(target_os = "linux"))]
    proxy_port: u16,
}

/// Serves the egress proxy of the Run `start`, whose Run home is
/// `folders`, recording what it decides in `decisions` and asking
/// `reviews` for the hosts a rule sends to review. The caller stops it once the Run's worker is gone, before the Run home goes.
///
/// # Errors
///
/// Returns the `jail_unavailable` message of a proxy that cannot listen.
fn serve_proxy(
    start: &Start,
    folders: &RunFolders,
    decisions: &Arc<Decisions>,
    reviews: &Arc<Reviews>,
) -> Result<ProxyHandle, String> {
    let socket = proxy_socket(&folders.dir, PROXY_SOCKET);
    let policy = JailPolicy::compile(
        start.profile,
        start.activity,
        &RunBinding::Task(start.task.clone()),
    );
    let provider = match start.route.provider {
        Provider::Claude => eawf_jail::provider::Provider::Claude,
        Provider::Codex => eawf_jail::provider::Provider::Codex,
    };
    #[cfg(target_os = "linux")]
    eawf_layout::private_socket_folder(&socket, eawf_layout::SocketAccess::Bind)
        .map_err(|error| format!("jail_unavailable: the egress proxy cannot listen: {error}"))?;
    let (sink, review): (Arc<dyn DecisionSink>, Option<Arc<dyn HostReview>>) =
        match reviews.of_proxy(decisions) {
            Some(asked) => (asked.clone(), Some(asked)),
            None => (decisions.clone(), None),
        };
    egress::serve(&socket, &policy, provider, &start.egress, sink, review).map_err(|error| {
        let listens = if cfg!(target_os = "linux") {
            socket.display().to_string()
        } else {
            "a loopback port".to_owned()
        };
        format!("jail_unavailable: the egress proxy cannot listen on {listens}: {error}")
    })
}

/// The loopback port `proxy` listens on.
#[cfg(not(target_os = "linux"))]
fn loopback_port(proxy: &ProxyHandle) -> u16 {
    let eawf_jail::proxy::server::Endpoint::Loopback(address) = proxy.endpoint();
    address.port()
}

/// Makes the Run's worktree, starts its worker with the provider session
/// id `session_id` and reads it to its end; a cap ending whose session may
/// resume gets one salvage turn, recorded as a second launch of `launch`
/// with the turn limit of its own. A retry Run that resumes its session goes
/// on with the message naming how `retry` ended.
///
/// Returns the Run's ending and what its last worker left.
async fn work(
    run: &RunContext<'_>,
    launch: RunLaunch,
    retry: Option<&Retry>,
    session_id: &str,
    controls: &mut Controls,
) -> (Ending, Left) {
    // Checked again, as a Run may wait long after its dispatch. Every
    // program of the Run starts below: its worker, a salvage turn and the
    // hook's gate.
    if let Err(refused) = checkout_checked(run.workers, run.state.repo()) {
        return (
            Ending::refused(refused.code.as_str(), refused.message),
            Left::default(),
        );
    }
    let main = run.state.repo().main_root.clone();
    let path = run
        .state
        .repo()
        .worktree(&run.start.task.as_str().to_lowercase());
    let task = run.start.task.clone();
    let own = run
        .start
        .review
        .as_ref()
        .and_then(|review| review.tree.clone());
    // The worktree is the one of the Run under review: were it gone, a new
    // one would be nobody's.
    if run.start.review.is_some() && own.is_none() && !path.exists() {
        let message = format!("{task} has no worktree to review in");
        return (
            Ending::refused("worktree_unavailable", message),
            Left::default(),
        );
    }
    let made = {
        let main = main.clone();
        tokio::task::spawn_blocking(move || match own {
            Some(tree) => worktree::verify_pointers(&tree, &main).map(|()| tree),
            None => worktree::ensure(&main, &path, &task),
        })
        .await
    };
    let tree = match made {
        // The macOS and Windows jails match resolved paths, and git names
        // its folders on Windows with `/`. The Linux jail binds the worktree
        // at the path it is given.
        #[cfg(not(target_os = "linux"))]
        Ok(Ok(tree)) => TaskWorktree {
            path: placed(&tree.path),
            git_dir: placed(&tree.git_dir),
            ..tree
        },
        #[cfg(target_os = "linux")]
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
    if run.start.batch.is_some() {
        match worktree_head(run.state, &tree, &run.start.task).await {
            Ok(head) => {
                run.head.get_or_init(|| head);
            }
            Err(message) => {
                return (
                    Ending::refused("worktree_unavailable", message),
                    Left::default(),
                );
            }
        }
    }
    let first = Turn {
        resume_prompt: match &run.start.resume {
            Some(_) => Some(crate::recovery::RESUME_STEER.to_owned()),
            None => retry.and_then(|retry| {
                retry
                    .left
                    .session
                    .as_ref()
                    .map(|_| exit::resume_steer(retry.class))
            }),
        },
        salvage: false,
        session_id: session_id.to_owned(),
        session: run.start.resume.clone(),
    };
    let (mut ending, left) = attempt(run, &main, &tree, first, controls).await;
    if run.start.review.is_some() {
        return (ending, left);
    }
    let session = left.resumable(run.workers, run.state, run.start.route.provider);
    let Some((cap, session)) = ending
        .exit_class
        .zip(session)
        // A Codex worker resumes no thread: its next turn would begin the
        // Task again.
        .filter(|&(class, _)| {
            run.start.route.provider == Provider::Claude && exit::salvages(Some(class), true)
        })
    else {
        commit(run, &main, &tree, &mut ending, controls).await;
        return (ending, left);
    };
    // The Run's ending carries the salvage turn's error, so the capped
    // turn's goes first.
    if let Some((code, message)) = ending.error {
        run.recorder.error(code, message).await;
    }
    run.recorder
        .write(Body::RunLaunch(RunLaunch {
            max_turns: turn_limit(run.start.route.max_turns, TurnKind::Salvage)
                .and_then(|turns| u32::try_from(turns).ok()),
            ..launch
        }))
        .await;
    let salvage = Turn {
        resume_prompt: Some(exit::SALVAGE_MESSAGE.to_owned()),
        salvage: true,
        session_id: session.clone(),
        session: Some(session),
    };
    let (turn, left) = attempt(run, &main, &tree, salvage, controls).await;
    // A turn refused at its launch has no class either, yet no report.
    let settled = match (turn.status, turn.exit_class) {
        (RunStatus::Failed, None) => exit::settle(Some(cap)),
        (_, class) => exit::settle_salvage(cap, class),
    };
    let mut ending = Ending {
        status: settled.status,
        exit_class: settled.exit_class,
        salvaged: settled.salvaged,
        // Of a Run whose salvage turn printed nothing, the capped turn's.
        error_output: turn
            .error_output
            .or(ending.error_output)
            .filter(|_| settled.status != RunStatus::Completed),
        ..turn
    };
    commit(run, &main, &tree, &mut ending, controls).await;
    (ending, left)
}

/// Reads the commit the branch of the worktree `tree` of `task` in `state` is
/// at, and whether an earlier Run left work on a path the Task may write: a
/// change in the worktree that no commit has, or one in a saved patch.
///
/// # Errors
///
/// Returns why git named no commit or cannot tell, or the log cannot be read.
async fn worktree_head(
    state: &RepoState,
    tree: &TaskWorktree,
    task: &TaskKey,
) -> Result<(ObjectId, bool), String> {
    let runs = state.load_runs().await.map_err(|error| error.to_string())?;
    let is_saved = !recovery::saved_work(state, runs, task).await.is_empty();
    let main = state.repo().main_root.clone();
    let claims = state.read(|index| index.write_claims(task.as_str()).to_vec());
    let (root, branch) = (tree.path.clone(), format!("refs/heads/{}", tree.branch));
    let read = tokio::task::spawn_blocking(move || {
        let head = eawf_git::repo::branch_commit(&main, &branch, eawf_git::CALL_LIMIT)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{branch} names no commit"))?;
        let changed = eawf_git::commit::changed_paths(&root).map_err(|error| error.to_string())?;
        let is_work = |path: &Vec<u8>| fix::is_claimed(&claims, &String::from_utf8_lossy(path));
        Ok::<_, String>((head, changed.iter().any(is_work)))
    });
    let (head, is_left) = read.await.map_err(|error| error.to_string())??;
    let head = ObjectId::try_from(head).map_err(|error| error.to_string())?;
    Ok((head, is_left || is_saved))
}

/// Commits the paths the report of a Run that ended COMPLETED lists, in
/// its Task worktree `tree` of the main checkout `main`, after the
/// repository's pre-commit hook passed in the Run's gate jail. A Run of a
/// Batch whose report says its work is not done leaves its changes in the
/// worktree. A refused commit, as of changes that differ from the report or
/// lie outside the Task's write claims, or reported paths of a Run without a
/// Batch, are recorded on the Run as a `run.error` with its code, and the Run
/// stays COMPLETED. A cancel that comes before the
/// hook passed stops the hook and makes `ending` CANCELLED, with no commit.
/// A refusal of the gate's proxy that was not recorded keeps the report from
/// sealing as one of the worker's does: nothing is committed and `ending` is
/// FAILED with the error `denial_unrecorded`. The Task's gates then run on the
/// commit, as [`prove`] says.
async fn commit(
    run: &RunContext<'_>,
    main: &Path,
    tree: &TaskWorktree,
    ending: &mut Ending,
    controls: &mut Controls,
) {
    let Some(report) = ending
        .report
        .as_ref()
        .filter(|_| ending.status == RunStatus::Completed)
    else {
        return;
    };
    let start = run.start;
    let Some(batch) = start.batch.clone() else {
        if report.changed_paths.is_empty() {
            return;
        }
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
    if !delivers(report) {
        return;
    }
    let gate = Writable::of(run.folders, tree).and_then(|_| {
        gate_jail(
            run.workers,
            main,
            &run.folders.dir,
            tree,
            (run.state.project(), &start.run),
            &gate_settings(start),
            run.decisions,
        )
    });
    let (gate, proxy) = match gate {
        Ok(gate) => gate,
        Err(error) => {
            run.recorder
                .error("jail_unavailable".to_owned(), error.to_string())
                .await;
            ending.commit_refused = true;
            return;
        }
    };
    // Asked between the hook and the commit: a Run that ends refused leaves
    // no commit. The proxy goes first, so it refuses nothing after that.
    let sealed = move || {
        drop(proxy);
        run.decisions.seal()
    };
    let committed = async {
        let reported = reported(run.state, start, &batch, tree, report).await?;
        let cancelled = controls.cancelled();
        commit_reported(run.state, reported, gate, cancelled, sealed).await
    }
    .await;
    let error = match committed {
        Ok(committed) => return prove(run, tree, (batch, committed.sha), ending, controls).await,
        Err(CommitError::Cancelled { request }) => return ending.cancel(request),
        Err(error) => error,
    };
    ending.commit_refused = true;
    if !matches!(error, CommitError::Unrecorded(_)) {
        for body in hook_output(run.workers, &start.run, &error) {
            run.recorder.write(body).await;
        }
        run.recorder
            .error(error.code().to_owned(), error.to_string())
            .await;
    }
    // Also after a hook that failed, which the refusal may have caused, but
    // not over a commit that stands without its step.
    if !matches!(error, CommitError::Store(_))
        && let Err(unrecorded) = run.decisions.seal()
    {
        let class = ending.exit_class.unwrap_or(RunExitClass::NoReport);
        let settled = exit::settle(Some(class));
        ending.status = settled.status;
        ending.exit_class = settled.exit_class;
        ending.salvaged = settled.salvaged;
        ending.error = Some(("denial_unrecorded".to_owned(), unrecorded.to_string()));
    }
}

/// The most bytes of the output of a pre-commit hook that a Run records.
const HOOK_OUTPUT_MAX: usize = 4 << 10;

/// The records of `run` that hold the end of what the pre-commit hook printed
/// when it refused the commit, as `error` says, without the secrets of the
/// environment of `workers`; none for another error. The next worker of the
/// Task reads them.
pub(crate) fn hook_output(workers: &Workers, run: &RunKey, error: &CommitError) -> Vec<Body> {
    let CommitError::PreCommit { output, .. } = error else {
        return Vec::new();
    };
    let secrets = Secrets::of(&workers.env);
    let text = error_output::scrubbed(output.as_bytes(), false, &secrets);
    let start = text.ceil_char_boundary(text.len().saturating_sub(HOOK_OUTPUT_MAX));
    error_output::messages(&text[start..])
        .into_iter()
        .map(|message| {
            Body::RunError(RunError {
                run: run.clone(),
                code: "pre_commit_output".to_owned(),
                class: ErrorSide::Worker,
                message,
                diagnostic_ref: None,
            })
        })
        .collect()
}

/// The commit that `report` of the Run `start` of `batch` asks for in its Task
/// worktree `tree` of the repository `state`.
///
/// # Errors
///
/// Returns [`CommitError::NotBegun`] when the log cannot be read.
async fn reported(
    state: &RepoState,
    start: &Start,
    batch: &BatchKey,
    tree: &TaskWorktree,
    report: &AgentReport,
) -> Result<Reported, CommitError> {
    let runs = state.load_runs().await.map_err(CommitError::NotBegun)?;
    let (claims, merged, worked_since) = state.read(|index| {
        (
            index.write_claims(start.task.as_str()).to_vec(),
            fix::merged(index, runs, &start.task),
            fix::worked_since(index, runs, batch, (&start.task, &start.run)),
        )
    });
    Ok(Reported {
        batch: batch.clone(),
        task: start.task.clone(),
        run: start.run.clone(),
        main: state.repo().main_root.clone(),
        tree: tree.clone(),
        paths: report.changed_paths.clone(),
        claims,
        message: format!("{}\n\n{}", start.title, report.summary),
        merged,
        worked_since,
    })
}

/// Commits in the Task worktree `tree` what `report` lists, the report an
/// earlier hub stored for the Run `start` of `batch` in `state` and stopped
/// before its commit had each record. No worker starts: the pre-commit hook
/// runs in the gate jail of the Run, in a Run home that goes when this ends.
/// No cancel ends it, as the Run is over.
///
/// Returns the commit.
///
/// # Errors
///
/// As [`crate::jail::commit::commit_reported`], and [`CommitError::Jail`] also
/// when the Run home cannot be made.
pub(crate) async fn commit_ended(
    workers: &Workers,
    state: &Arc<RepoState>,
    start: &Start,
    batch: &BatchKey,
    (tree, report): (&TaskWorktree, &AgentReport),
) -> Result<ObjectId, CommitError> {
    let unavailable = |error: &dyn std::fmt::Display| {
        CommitError::Jail(eawf_jail::LaunchError::JailUnavailable {
            backend: eawf_jail::Backend::for_host(),
            reason: error.to_string(),
        })
    };
    // Without it the hook would count as one that failed.
    #[cfg(target_os = "linux")]
    crate::jail::backend_ready(workers.confinement, &workers.bwrap)?;
    let binding = RunBinding::Task(start.task.clone());
    let digest = JailPolicy::compile(start.profile, start.activity, &binding).digest();
    let digest = digest.map_err(|error| unavailable(&error))?;
    let home = workers.run_home(state.project(), &start.run);
    private_folders()
        .create(&home)
        .map_err(|error| unavailable(&error))?;
    let committed = async {
        let decisions = Arc::new(Decisions::new(
            start.run.clone(),
            store_activity(start.activity),
            digest,
            Arc::clone(state),
            home.join(GATE_HOME)
                .join(GATE_FOLDERS[0])
                .join(REFUSAL_FILE),
        ));
        let (gate, proxy) = gate_jail(
            workers,
            &state.repo().main_root,
            &home,
            tree,
            (state.project(), &start.run),
            &gate_settings(start),
            &decisions,
        )?;
        let sealed = move || {
            drop(proxy);
            decisions.seal()
        };
        let reported = reported(state, start, batch, tree, report).await?;
        let cancelled = std::future::pending();
        commit_reported(state, reported, gate, cancelled, sealed).await
    }
    .await;
    workers.remove_run_home(state.project(), &start.run).await;
    committed.map(|committed| committed.sha)
}

/// Runs the gates of the Run's Task on `commit`, which the hub made of its
/// work in the Task worktree `tree`, for the Batch `batch`, and notes in
/// `ending` whether they passed. Gates that could not be run prove nothing:
/// a `run.error` and a notice say `gates_not_run`, with the cause. The Run stays
/// COMPLETED either way; a cancel that comes before the last gate ended makes
/// `ending` CANCELLED.
async fn prove(
    run: &RunContext<'_>,
    tree: &TaskWorktree,
    (batch, commit): (BatchKey, ObjectId),
    ending: &mut Ending,
    controls: &mut Controls,
) {
    let proof = Proof {
        task: run.start.task.clone(),
        run: run.start.run.clone(),
        commit,
        tree: tree.clone(),
        settings: gate_settings(run.start),
        limit: GATE_LIMIT,
    };
    let gated = gates::prove(run.workers, run.state, batch, &proof, controls.cancelled()).await;
    ending.proved = Some(gated.as_ref().is_ok_and(|gated| gated.passed));
    match gated {
        Ok(_) => {}
        Err(GateError::Cancelled { request }) => ending.cancel(request),
        Err(error) => {
            let text = gates::file_not_run(run.state, &proof, &error).await;
            let code = crate::notice::Cause::GatesNotRun.as_str().to_owned();
            run.recorder.error(code, text).await;
        }
    }
}

/// What the gate jails of the Run `start` are made from.
pub(crate) fn gate_settings(start: &Start) -> GateSettings {
    GateSettings {
        activity: start.activity,
        profile: start.profile,
        egress: start.egress.clone(),
        folders: start.program.folders.clone(),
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
    controls: &mut Controls,
) -> (Ending, Left) {
    let start = run.start;
    let contract = match &start.program.contract {
        None => None,
        Some(contract) => match contract.line(
            &start.prompt,
            turn.resume_prompt.as_deref(),
            &tree.path,
            &turn.session_id,
            turn.kind(),
            start.review.is_some(),
        ) {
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
    let writable = match Writable::of(run.folders, tree) {
        Ok(writable) => writable,
        Err(error) => {
            return (
                Ending::refused("jail_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    // Read at each launch, never kept from the dispatch: a new token is used
    // at once, and one that is gone starts nothing.
    let credential = match run.workers.credential(start.route.provider, start.auth) {
        Ok(credential) => credential,
        Err(refused) => {
            let code = refused.code.as_str();
            return (Ending::refused(code, refused.message), Left::default());
        }
    };
    if start.route.provider == Provider::Codex {
        let written = codex::session::write_home(&run.folders.home, start.auth);
        #[cfg(not(target_os = "linux"))]
        let written = written.and_then(|()| link_codex_login(&run.folders.home, &credential));
        if let Err(error) = written {
            return (
                Ending::refused(
                    "run_home_unavailable",
                    format!("cannot write the private Codex home: {error}"),
                ),
                Left::default(),
            );
        }
    }
    // claude -p names the Run settings file and the provider session on
    // its command line, so its command is built once the Run home exists.
    let cli = match start.driver {
        Some(Driver::Cli) => {
            match cli_launch(run, main, &writable, &credential, &turn, controls).await {
                Ok(launch) => Some(launch),
                Err(ending) => return (*ending, Left::default()),
            }
        }
        Some(Driver::Sdk) | None => None,
    };
    let program = cli.as_ref().map_or(&start.program, |(program, _)| program);
    let Started {
        process: mut worker,
        known_limit,
    } = match start_process(run, main, &writable, &credential, program) {
        Ok(started) => started,
        Err(error) => {
            return (
                Ending::refused("jail_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    #[cfg(test)]
    let known_limit = known_limit.or_else(|| run.workers.forced_limit.clone());
    run.recorder.phase(RunPhaseName::Spawned, None).await;
    run.recorder.known_limit(known_limit.as_ref()).await;
    let (stdin, stdout, stderr) = match worker.streams() {
        Ok(streams) => streams,
        Err(message) => {
            worker.kill().await;
            return (
                Ending::refused("jail_unavailable", message),
                Left::default(),
            );
        }
    };
    let error_output = ErrorOutput::read(stderr, secrets(run, &writable, &credential));
    // A driver's session reads and writes the pipes on a task of its own,
    // which the cut ends too.
    let (stdin, input) = cuttable(stdin);
    let (stdout, output) = cuttable(stdout);
    let mut pipes = Some((input, output));
    // The Codex app-server speaks JSON-RPC, so its session speaks the
    // worker protocol in its place.
    let (stdin, stdout): (WorkerInput, WorkerOutput) = match start.route.provider {
        Provider::Claude => match cli {
            None => (Box::new(stdin), Box::new(stdout)),
            // claude -p speaks stream-json, so its session speaks the
            // worker protocol in its place.
            Some((_, login)) => {
                let (home, tmp) = cli_run_paths(run.workers, run.folders);
                let cli_run = cli::adapter::CliRun {
                    login,
                    effort: start.route.effort.clone(),
                    // Claude Code ends when the session to resume is not
                    // there, so only a session that holds the packet gets
                    // the other message.
                    prompt: turn
                        .resume_prompt
                        .clone()
                        .unwrap_or_else(|| start.prompt.clone()),
                    pid: worker.process.id(),
                    jailed: worker.jailed,
                    run: start.run.clone(),
                    reviewer: start.review.is_some(),
                    cwd: tree.path.clone(),
                    home: home.to_path_buf(),
                    tmp: tmp.to_path_buf(),
                };
                let (output, input) = cli::adapter::attach(cli_run, stdout, stdin);
                (Box::new(input), Box::new(output))
            }
        },
        Provider::Codex => {
            let codex_run = codex::session::CodexRun {
                run: start.run.clone(),
                auth: start.auth,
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
        steps: start.batch.as_ref().map(|batch| Steps {
            state: run.state,
            batch,
            task: &start.task,
            run: &start.run,
            head: run.head.get(),
            session: turn.session_id.clone(),
            opened: false,
        }),
        decisions: run.decisions,
        reviews: run.reviews,
        greeted: start
            .review
            .as_ref()
            .map(|review| Arc::clone(&review.greeted)),
        reviewer: start.review.is_some(),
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
        turns: start
            .route
            .max_turns
            .filter(|_| start.route.provider == Provider::Codex)
            .map(Turns::new),
        controls,
        kill_at: None,
        salvage: turn.salvage,
        // Codex goes on with no thread: its new one opened with the packet.
        steer: turn
            .resume_prompt
            .filter(|_| start.route.provider == Provider::Codex),
        oom: None,
        state: run.state,
        scheduler: run.scheduler,
        stall: StallWatch::new(
            &run.scheduler.stalls,
            &run.workers.user_config,
            start,
            run.state.project(),
        ),
        to_review: VecDeque::new(),
    };
    if let Some(line) = contract {
        session.write_line(&line).await;
    }
    session.read(stdout, &mut worker, &mut pipes).await;
    let ended = worker.wait().await;
    // A process the worker left may hold the pipes; the hub does not.
    drop(pipes);
    // The report seals only once each refusal of a review that ended with the
    // worker is written or counted against it.
    run.reviews.idle().await;
    let (mut ending, left) = session.ending(ended).await;
    if ending.status != RunStatus::Completed {
        ending.error_output = error_output.ended().await;
    }
    (ending, left)
}

/// Returns the secrets of the environment a worker of `run` starts with, in
/// the folders `writable` and signed in with `credential`.
fn secrets(run: &RunContext<'_>, writable: &Writable, credential: &Credential) -> Secrets {
    Secrets::of(&jail_env(
        &run.workers.env,
        &RunEnv {
            run: &run.start.run,
            credential,
            home: &writable.home,
            tmp: &writable.tmp,
            // The back end's own, and no secret.
            path: "".as_ref(),
            toolchain_cache: &writable.cache,
        },
    ))
}

/// Builds the `claude -p` program of the `cli` Run `run`, playing `turn` in
/// the main checkout `main` with the folders `writable`, signed in with
/// `credential`, once `claude auth status`, started in the Run's own jail as
/// the worker will be, named the login it runs on. A cancel from `controls`
/// ends that wait.
///
/// Returns the program and that login.
///
/// # Errors
///
/// Returns the Run's ending when the jail does not start, no login is
/// named, the program cannot be built, or the Run was cancelled meanwhile.
async fn cli_launch(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    credential: &Credential,
    turn: &Turn,
    controls: &mut Controls,
) -> Result<(WorkerProgram, AuthSource), Box<Ending>> {
    let claude = &run.start.program.program;
    let refused = |error: cli::adapter::CommandError| {
        Box::new(Ending::refused(error.code(), error.to_string()))
    };
    let unjailed = |reason: String| Box::new(Ending::refused("jail_unavailable", reason));
    let program = cli::adapter::status(claude);
    let mut status = start_process(run, main, writable, credential, &program)
        .map_err(|error| unjailed(error.to_string()))?
        .process;
    let mut error_output = None;
    let login = match status.streams() {
        // The program reads no input, so its input closes at once.
        Ok((_, printed, stderr)) => {
            let secrets = secrets(run, writable, credential);
            error_output = Some(ErrorOutput::read(stderr, secrets));
            tokio::select! {
                login = cli::adapter::login(printed, run.start.auth) => login.map_err(refused),
                stamp = controls.cancelled() => Err(Box::new(Ending::cancelled(stamp))),
            }
        }
        Err(message) => Err(unjailed(message)),
    };
    status.kill().await;
    let login = match (login, error_output) {
        (Err(mut ending), Some(error_output)) => {
            ending.error_output = error_output.ended().await;
            return Err(ending);
        }
        (login, _) => login?,
    };
    let (home, _) = cli_run_paths(run.workers, run.folders);
    let reviewer = run.start.review.is_some();
    let route = &run.start.route;
    let own = &run.folders.home;
    cli::adapter::command(
        claude,
        route,
        own,
        home,
        &turn.session_id,
        turn.kind(),
        reviewer,
    )
    .map(|program| (program, login))
    .map_err(refused)
}

/// Links `auth.json` in the private Codex home `home` to the operator's
/// login file `credential` names, as the jails of macOS and Windows cannot
/// bind the file there. The link names the file with its links resolved,
/// the one path the jail lets the Run read. The file itself is never opened; a
/// credential other than a Codex login makes no link.
///
/// A later worker of the same Run finds the link made and keeps it.
/// Anything else at that path is the Run's own doing and is left alone.
///
/// # Errors
///
/// Returns the I/O error of making the link, and `AlreadyExists` when
/// something other than this link is in its place. Windows lets an account
/// make links only in Developer Mode, which the error then names.
// Built for the Linux tests too.
#[cfg(any(not(target_os = "linux"), test))]
fn link_codex_login(home: &Path, credential: &Credential) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    let Credential::Codex { file } = credential else {
        return Ok(());
    };
    let (link, file) = (home.join("auth.json"), resolved(file));
    match symlink(&file, &link) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if std::fs::read_link(&link).is_ok_and(|target| is_named(&target, &file)) {
                Ok(())
            } else {
                Err(Error::new(
                    ErrorKind::AlreadyExists,
                    format!("{} is not the link to the Codex login", link.display()),
                ))
            }
        }
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(PRIVILEGE_NOT_HELD) => Err(Error::new(
            ErrorKind::PermissionDenied,
            "Windows lets this account link no file, so the Codex login cannot reach the Run; turn on Developer Mode in the Windows settings, then dispatch again",
        )),
        made => made,
    }
}

/// The Windows error of a link made by an account that may make none.
#[cfg(windows)]
const PRIVILEGE_NOT_HELD: i32 = 1314;

/// Returns whether a link's `target` names `file` as it was linked; Windows
/// may give the target in its `\\?\` form.
fn is_named(target: &Path, file: &Path) -> bool {
    if cfg!(windows) {
        lies_in(target, file) && lies_in(file, target)
    } else {
        target == file
    }
}

/// Returns the home and the temporary folder of the Run home `folders` as
/// the program of a `cli` Run of `workers` sees them. The Linux jail shows
/// them at the operator's home and at `/tmp`; without that jail, and on
/// macOS and Windows, the program uses the Run's own folders.
fn cli_run_paths<'a>(workers: &'a Workers, folders: &'a RunFolders) -> (&'a Path, &'a Path) {
    let home = cli::adapter::seen_home(workers.confinement, &folders.home, &workers.operator_home);
    let tmp = if cfg!(target_os = "linux") && workers.confinement == Confinement::Jail {
        Path::new("/tmp")
    } else {
        &folders.tmp
    };
    (home, tmp)
}

/// Starts `program`, a worker program of `run`, in its jail on Linux,
/// working in the Task worktree of the main checkout `main` with the folders
/// `writable` and signed in with `credential`.
#[cfg(target_os = "linux")]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    credential: &Credential,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    let (workers, folders, start) = (run.workers, run.folders, run.start);
    let confinement = workers.confinement;
    let relay = jail_relay(workers)?;
    let bound = (run.state.project(), start);
    let jail = eawf_jail::RunJail {
        credential: credential.clone(),
        ..run_jail(workers, main, folders, writable, bound, program, relay)
    };
    eawf_jail::linux::launch_worker(
        &jail,
        &workers.env,
        &program.program,
        &program.args,
        confinement,
    )
    .map(|child| {
        let mut started = WorkerProcess::program(child);
        started.process.jailed = confinement == Confinement::Jail;
        started
    })
}

/// Returns the relay a jail of `workers` starts its program through;
/// `None` when they run without a jail.
///
/// # Errors
///
/// Returns `jail_unavailable` naming the relay when it is not installed.
#[cfg(target_os = "linux")]
fn jail_relay(workers: &Workers) -> Result<Option<PathBuf>, eawf_jail::LaunchError> {
    if workers.confinement != Confinement::Jail {
        return Ok(None);
    }
    crate::jail::relay_ready(&workers.relay)?;
    Ok(Some(workers.relay.clone()))
}

/// Returns the jail of one process of the Run `start`, working in the
/// Task worktree `tree` of the main checkout `main` with the toolchain
/// folders of `program`, in a transient scope of its own, started through
/// `relay` when it is one. It holds no provider credential: only the caller
/// that starts the Run's worker puts one in.
#[cfg(target_os = "linux")]
fn run_jail(
    workers: &Workers,
    main: &Path,
    folders: &RunFolders,
    writable: &Writable,
    (project, start): (&ProjectCode, &Start),
    program: &WorkerProgram,
    relay: Option<PathBuf>,
) -> eawf_jail::RunJail {
    eawf_jail::RunJail {
        run: start.run.clone(),
        operator_home: workers.operator_home.clone(),
        run_home: writable.home.clone(),
        run_tmp: writable.tmp.clone(),
        proxy_socket: proxy_socket(&folders.dir, PROXY_SOCKET),
        relay,
        main_checkout: main.to_path_buf(),
        workspace: if start.activity == Activity::Review {
            eawf_jail::Workspace::ReadOnlyWorktree {
                path: writable.worktree.clone(),
                git_admin: writable.git_admin.clone(),
            }
        } else {
            eawf_jail::Workspace::Worktree {
                path: writable.worktree.clone(),
                git_admin: writable.git_admin.clone(),
            }
        },
        toolchain_dirs: program.folders.clone(),
        toolchain_cache: writable.cache.clone(),
        credential: Credential::None,
        limits: LIMITS,
        scope: eawf_jail::scope_unit(&workers.instance, project, &start.run, launch_stamp()),
    }
}

/// Returns the gate jail the pre-commit hook or a gate of the Run `run` runs
/// in and its egress proxy, which records what it decides in `decisions` and
/// serves until the handle is dropped. The jail shows the Task worktree `tree`
/// of the main checkout `main` and the tool folders of `settings`, in a scope
/// of its own, with no provider credential, and an empty home, temporary
/// folder and tool cache made in the Run home `dir`. The Run need not be live.
///
/// # Errors
///
/// Returns `jail_unavailable` when the relay is not installed, `dir` or a
/// folder of the worktree is not the hub's own, the gate's home is not a fresh
/// folder or the proxy cannot listen.
#[cfg(target_os = "linux")]
pub(crate) fn gate_jail(
    workers: &Workers,
    main: &Path,
    dir: &Path,
    tree: &TaskWorktree,
    (project, run): (&ProjectCode, &RunKey),
    settings: &GateSettings,
    decisions: &Arc<Decisions>,
) -> Result<(GateJail, Option<ProxyHandle>), eawf_jail::LaunchError> {
    let relay = jail_relay(workers)?;
    for folder in [dir, &tree.path, &tree.git_dir] {
        own_folder(folder)?;
    }
    let home = fresh_gate_home(dir)?;
    let socket = proxy_socket(dir, GATE_PROXY_SOCKET);
    let refused = |error: &dyn std::fmt::Display| eawf_jail::LaunchError::JailUnavailable {
        backend: eawf_jail::Backend::for_host(),
        reason: format!(
            "the gate's egress proxy cannot listen on {}: {error}",
            socket.display()
        ),
    };
    eawf_layout::private_socket_folder(&socket, eawf_layout::SocketAccess::Bind)
        .map_err(|error| refused(&error))?;
    let sink = Arc::clone(decisions);
    let proxy = egress::serve_gate(&socket, settings.profile, &settings.egress, sink)
        .map_err(|error| refused(&error))?;
    let [run_tmp, toolchain_cache] = GATE_FOLDERS.map(|name| home.join(name));
    let gate = GateJail {
        jail: eawf_jail::RunJail {
            run: run.clone(),
            operator_home: workers.operator_home.clone(),
            run_home: home,
            run_tmp,
            proxy_socket: socket,
            relay,
            main_checkout: main.to_path_buf(),
            workspace: eawf_jail::Workspace::Worktree {
                path: tree.path.clone(),
                git_admin: tree.git_dir.clone(),
            },
            toolchain_dirs: settings.folders.clone(),
            toolchain_cache,
            credential: Credential::None,
            limits: LIMITS,
            scope: eawf_jail::scope_unit(&workers.instance, project, run, launch_stamp()),
        },
        hub: workers.env.clone(),
        confinement: workers.confinement,
        limit: HOOK_LIMIT,
    };
    Ok((gate, Some(proxy)))
}

/// Makes the gate jail's home in the Run home `dir`, with its
/// [`GATE_FOLDERS`]. A folder already there is one a hub that stopped
/// during a hook left behind, as no worker can write in `dir`, and goes
/// first.
///
/// # Errors
///
/// Returns `jail_unavailable` when anything but a folder stands there, a
/// link included, which is not followed, or a folder cannot be removed or
/// made.
#[cfg(target_os = "linux")]
fn fresh_gate_home(dir: &Path) -> Result<PathBuf, eawf_jail::LaunchError> {
    let home = dir.join(GATE_HOME);
    let refused = |reason: String| eawf_jail::LaunchError::JailUnavailable {
        backend: eawf_jail::Backend::for_host(),
        reason: format!("the gate's home {}: {reason}", home.display()),
    };
    let failed = |error: std::io::Error| refused(error.to_string());
    match std::fs::symlink_metadata(&home) {
        Ok(found) if found.is_dir() => remove_folder(&home).map_err(failed)?,
        Ok(_) => return Err(refused("it is not a folder".to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    let mut builder = DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&home).map_err(failed)?;
    for name in GATE_FOLDERS {
        builder.create(home.join(name)).map_err(failed)?;
    }
    Ok(home)
}

/// Returns the gate jail off Linux, where the jail launcher starts no
/// hook, as it starts nothing outside a worker Run; so no proxy is served.
#[cfg(not(target_os = "linux"))]
fn gate_jail(
    _workers: &Workers,
    _main: &Path,
    _dir: &Path,
    _tree: &TaskWorktree,
    _run: (&ProjectCode, &RunKey),
    _settings: &GateSettings,
    _decisions: &Arc<Decisions>,
) -> Result<(GateJail, Option<ProxyHandle>), eawf_jail::LaunchError> {
    Ok((GateJail { limit: HOOK_LIMIT }, None))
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

/// Starts `program`, a worker program of `run`, in its seatbelt jail,
/// working in the Task worktree of the main checkout `main` with the folders
/// `writable` and signed in with `credential`.
#[cfg(target_os = "macos")]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    credential: &Credential,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    let workers = run.workers;
    let sandbox = run_sandbox(
        main,
        writable,
        run.start,
        credential,
        program,
        run.proxy_port,
    );
    eawf_jail::macos::launch_run(
        &sandbox,
        &workers.env,
        &program.program,
        &program.args,
        workers.confinement,
    )
    .map(WorkerProcess::program)
}

/// Returns the seatbelt jail of one process of the Run `start` signed in
/// with `credential`, working in the Task worktree of the main checkout
/// `main` with the toolchain folders of `program`, its one route out the
/// egress proxy on the loopback port `proxy_port`. Seatbelt matches resolved
/// paths, so every path it matches is named with its links resolved.
// Built for the Linux tests too, which check what it renders.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
fn run_sandbox(
    main: &Path,
    writable: &Writable,
    start: &Start,
    credential: &Credential,
    program: &WorkerProgram,
    proxy_port: u16,
) -> eawf_jail::macos::RunSandbox {
    eawf_jail::macos::RunSandbox {
        run: start.run.clone(),
        run_home: writable.home.clone(),
        run_tmp: writable.tmp.clone(),
        proxy_port,
        main_checkout: resolved(main),
        workspace: if start.activity == Activity::Review {
            eawf_jail::macos::Workspace::ReadOnlyWorktree {
                path: writable.worktree.clone(),
                git_admin: writable.git_admin.clone(),
            }
        } else {
            eawf_jail::macos::Workspace::Worktree {
                path: writable.worktree.clone(),
                git_admin: writable.git_admin.clone(),
            }
        },
        toolchain_dirs: program
            .folders
            .iter()
            .map(|folder| resolved(folder))
            .collect(),
        toolchain_cache: writable.cache.clone(),
        credential: match credential {
            Credential::Codex { file } => Credential::Codex {
                file: resolved(file),
            },
            Credential::Claude { .. } | Credential::ApiKey(_) | Credential::None => {
                credential.clone()
            }
        },
        limits: eawf_jail::macos::Limits {
            tasks_max: TASKS_MAX,
        },
    }
}

/// Starts `program`, a worker program of `run`, in a container of its own
/// with the Run's job limits, working in the Task worktree of the main
/// checkout `main` with the folders `writable` and signed in with
/// `credential`. A limit that did not apply comes back with the
/// started worker.
#[cfg(windows)]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    credential: &Credential,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    use eawf_jail::windows::request::entries;
    use eawf_jail::windows::spawn::{JOB_PLAN, Mxc, start};

    let workers = run.workers;
    if workers.confinement != Confinement::Jail {
        return start_unjailed(run, writable, credential, program).map(WorkerProcess::program);
    }
    let container = run_container(
        workers,
        main,
        writable,
        (run.start, credential),
        program,
        run.proxy_port,
    )
    .map_err(unfit)?;
    let Started {
        process,
        known_limit,
    } = start(&Mxc, || container.request(&workers.env, entries), JOB_PLAN)?;
    Ok(Started {
        process: WorkerProcess {
            process: Process::Container {
                id: process.id(),
                container: Some(process),
            },
            jailed: false,
            exited: None,
        },
        known_limit,
    })
}

/// Starts `program` with the folders and variables of `run` signed in with
/// `credential` but no container, on top of the hub's own environment, for a
/// test build's `Confinement::Off`; a release build has no such value.
#[cfg(windows)]
fn start_unjailed(
    run: &RunContext<'_>,
    writable: &Writable,
    credential: &Credential,
    program: &WorkerProgram,
) -> Result<Child, eawf_jail::LaunchError> {
    use std::process::Stdio;

    let env = &run.workers.env;
    let path = variable(env, "PATH").map_or_else(
        || std::env::var_os("PATH").unwrap_or_default(),
        ToOwned::to_owned,
    );
    let proxy = format!("http://127.0.0.1:{}", run.proxy_port);
    let mut command = eawf_layout::process::command(&program.program);
    command
        .args(&program.args)
        .envs(jail_env(
            env,
            &RunEnv {
                run: &run.start.run,
                credential,
                home: &writable.home,
                tmp: &writable.tmp,
                path: &path,
                toolchain_cache: &writable.cache,
            },
        ))
        .envs(["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"].map(|name| (name, &proxy)))
        .current_dir(&writable.worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| eawf_jail::LaunchError::JailUnavailable {
            backend: eawf_jail::Backend::Mxc,
            reason: format!(
                "cannot start {}: {error}",
                Path::new(&program.program).display()
            ),
        })
}

/// Returns the container of one process of the Run `start` signed in with
/// `credential`, working in the Task worktree of the main checkout `main`:
/// it reads the tools on the hub's `PATH` and the folders of `program`, and
/// its one route out is the egress proxy on the loopback port `proxy_port`.
/// The container's policy matches resolved paths, so every path is named
/// with its links resolved.
///
/// # Errors
///
/// Returns why a path cannot stand in the policy, or which of Node and Git
/// is missing.
#[cfg(windows)]
fn run_container(
    workers: &Workers,
    main: &Path,
    writable: &Writable,
    (start, credential): (&Start, &Credential),
    program: &WorkerProgram,
    proxy_port: u16,
) -> Result<eawf_jail::windows::request::RunContainer, eawf_jail::windows::request::RequestError> {
    use eawf_jail::windows::request::{
        PolicyPath, RequestError, RunContainer, ToolList, Workspace,
    };

    let policy = |path: &Path| PolicyPath::from_host(&resolved(path));
    let unset = |name: &str| RequestError::NotFullyQualified {
        path: format!("%{name}%"),
    };
    let profile = resolved(&workers.operator_home);
    let own = Path::new(&program.program);
    // The Agent SDK worker starts the claude inside its SDK folder, which is
    // one of the program's folders.
    let claude = match start.driver {
        Some(Driver::Cli) => own.parent().map(policy).transpose()?,
        Some(Driver::Sdk) | None => None,
    };
    let worker = program
        .folders
        .iter()
        .map(|folder| policy(folder))
        .collect::<Result<Vec<_>, _>>()?;
    let tools = ToolList::find(
        variable(&workers.env, "PATH").unwrap_or_default(),
        &profile,
        claude,
        &worker,
        |file| std::fs::canonicalize(file).ok(),
    )?;
    let config = workers.user_config.parent().unwrap_or(&workers.user_config);
    // Every instance's configuration lies in the one folder of eawf's name.
    let config = config
        .parent()
        .filter(|shared| shared.ends_with("eawf"))
        .unwrap_or(config);
    let modules = variable(&workers.env, "ProgramFiles")
        .map(|folder| Path::new(folder).join(r"WindowsPowerShell\Modules"))
        .filter(|folder| folder.is_dir());
    let path = PolicyPath::from_host(&writable.worktree)?;
    let git_admin = PolicyPath::from_host(&writable.git_admin)?;
    Ok(RunContainer {
        run: start.run.clone(),
        program: policy(own)?,
        args: program
            .args
            .iter()
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| RequestError::NotUnicode {
                        what: arg.to_string_lossy().into_owned(),
                    })
            })
            .collect::<Result<_, _>>()?,
        workspace: if start.activity == Activity::Review {
            Workspace::ReadOnlyWorktree { path, git_admin }
        } else {
            Workspace::Worktree { path, git_admin }
        },
        run_home: PolicyPath::from_host(&writable.home)?,
        run_tmp: PolicyPath::from_host(&writable.tmp)?,
        toolchain_cache: PolicyPath::from_host(&writable.cache)?,
        main_checkout: policy(main)?,
        operator_profile: PolicyPath::from_host(&profile)?,
        user_config: policy(config)?,
        hub_home: policy(workers.runs.parent().unwrap_or(&workers.runs))?,
        system_root: policy(Path::new(
            variable(&workers.env, "SYSTEMROOT").ok_or_else(|| unset("SYSTEMROOT"))?,
        ))?,
        powershell_modules: modules.as_deref().map(policy).transpose()?,
        tools,
        credential: credential.clone(),
        proxy_port,
    })
}

/// The input a worker reads the hub's lines from.
type WorkerInput = Box<dyn AsyncWrite + Send + Unpin>;

/// The output the hub reads a worker's protocol, or its error output, from.
type WorkerOutput = Box<dyn AsyncRead + Send + Unpin>;

/// The senders whose drop cuts a worker's input and output pipe: see
/// [`Cuttable`].
type Pipes = (oneshot::Sender<Infallible>, oneshot::Sender<Infallible>);

/// A call of the worker that waits for its review.
struct ToReview {
    request: GuardJudge,
    rule: RuleId,
    tier: Tier,
    /// When it is refused for want of a verdict.
    until: Instant,
}

/// The review of the call with the id it gives beside its answer.
type UnderReview<'a> = Pin<Box<dyn Future<Output = (u64, Answered)> + Send + 'a>>;

/// The steps one worker of a Run takes for its Task in the journal of the
/// Task's Batch. One that is not journalled is logged: the Run goes on, as
/// its worker cannot be told.
struct Steps<'a> {
    state: &'a RepoState,
    batch: &'a BatchKey,
    task: &'a TaskKey,
    run: &'a RunKey,
    /// The commit the worktree was at before the Run's first worker, and
    /// whether an earlier Run left work; `None` when nobody looked.
    head: Option<&'a (ObjectId, bool)>,
    /// The session the worker was started for.
    session: String,
    /// Whether the worker's session is open.
    opened: bool,
}

impl Steps<'_> {
    /// Journals `dispatched` once the worker's session `session` is open,
    /// unless the Task's last step is the `dispatched` of this Run, as in a
    /// salvage turn or after a hub restart.
    async fn opened(&mut self, session: &str) {
        if std::mem::replace(&mut self.opened, true) {
            return;
        }
        let stands = self.state.read(|index| {
            let runs = index.runs_loaded()?;
            let step = index
                .last_steps(self.batch.as_str(), runs)?
                .get(self.task.as_str())?;
            Some(
                matches!(step.step, BatchStepDone::Dispatched(_))
                    && step.run.as_ref() == Some(self.run),
            )
        });
        if stands != Some(true) {
            self.journal(BatchStepDone::Dispatched(DispatchedRef {
                provider_session: session.to_owned(),
                head: self.head.map(|(head, _)| head.clone()),
                had_changes: self.head.is_none_or(|(_, had_changes)| *had_changes),
            }))
            .await;
        }
    }

    /// Journals `reported` with the verdict of the stored `report`, after
    /// `dispatched` for a worker that never named its session.
    async fn reported(&mut self, report: &AgentReport) {
        let session = self.session.clone();
        self.opened(&session).await;
        let verdict = stored_verdict(report.verdict);
        self.journal(BatchStepDone::Reported(ReportedRef { verdict }))
            .await;
    }

    async fn journal(&self, step: BatchStepDone) {
        let (task, run) = (Some(self.task.clone()), Some(self.run.clone()));
        let written = journal::append(self.state, self.batch.clone(), task, run, step).await;
        if let Err(error) = written {
            tracing::error!(run = self.run.as_str(), %error, "a Batch step was not journalled");
        }
    }
}

/// The hub's reading of one worker's protocol.
struct Session<'a, 'r> {
    recorder: &'a Recorder<'r>,
    /// The Batch steps of the worker; `None` for a Run without a Batch.
    steps: Option<Steps<'a>>,
    /// The Run's boundary decisions.
    decisions: &'a Decisions,
    /// The Run's reviews.
    reviews: &'a Reviews,
    /// Set at the `hello` of a reviewer Run, for the Run that asked.
    greeted: Option<Arc<OnceLock<()>>>,
    /// Whether the Run is a reviewer Run, whose tool calls that ask the hub
    /// are all refused.
    reviewer: bool,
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
    /// The controls of the Run.
    controls: &'a mut Controls,
    /// The cancel request sent, once one is.
    cancel: Option<RequestStamp>,
    /// When the hub kills the worker, once its input is closed for good.
    kill_at: Option<Instant>,
    /// Why the hub stopped the worker, which kills it.
    stop: Option<Stop>,
    /// The error recorded before the ending, as its code and message.
    error: Option<(String, String)>,
    /// What the provider messages say about the ending.
    observed: Observed,
    /// The token cap this worker is stopped at.
    token_cap: Option<u64>,
    /// The turns of a Codex worker against the Run's limit; `None` without
    /// one, and for a Claude worker, whose program holds the limit itself.
    turns: Option<Turns>,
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
    /// The calls that wait for their review, in the order they came.
    to_review: VecDeque<ToReview>,
}

impl<'a> Session<'a, '_> {
    /// Reads `stdout` and passes the Run's controls on until the worker's output
    /// ends or the hub stops the worker, killing `worker` when it outlives
    /// a closed input by [`EXIT_GRACE`]. A process that left the worker's
    /// tree can hold the output open after that kill, so the hub reads on
    /// for [`OUTPUT_DRAIN`], then cuts `pipes` and gives a driver's session
    /// as long again to hand over what it read.
    ///
    /// The calls under review are decided one at a time beside all that, so
    /// a verdict kept for one answers the next equal one. A review ends with
    /// the work of the worker that waits for it.
    async fn read(
        &mut self,
        stdout: impl AsyncRead + Unpin,
        worker: &mut WorkerProcess,
        pipes: &mut Option<Pipes>,
    ) {
        let mut lines = BufReader::new(stdout).lines();
        let mut drain_until: Option<Instant> = None;
        let mut controls_open = true;
        let mut reviewing: Option<UnderReview<'a>> = None;
        let mut waiting = self.reviews.waiting();
        loop {
            // A worker whose input broke is still cancelled and watched
            // until it is killed.
            let working = self.cancel.is_none() && self.report.is_none() && drain_until.is_none();
            if !working {
                reviewing = None;
                self.to_review.clear();
                self.reviews.end();
            }
            if reviewing.is_none() {
                reviewing = self.next_review();
            }
            self.stall.awaits_review(*waiting.borrow_and_update() > 0);
            tokio::select! {
                line = lines.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    self.stall.heard();
                    let greeted = self.hello.is_some();
                    self.line(&line).await;
                    if !greeted && self.hello.is_some() {
                        // The worker runs in its own scope by its hello.
                        self.oom = OomWatch::start(worker.process.id());
                    }
                    if self.stop.is_some() {
                        worker.kill().await;
                        break;
                    }
                    // A cancel the line met has set its own deadline.
                    if self.report.is_some() && working && self.kill_at.is_none() {
                        self.close_input();
                    }
                }
                control = self.controls.next(), if controls_open && working => {
                    match control {
                        Some(Control::Send(message)) => {
                            self.send(&HubToWorker::Control(message)).await;
                        }
                        Some(Control::Cancel(stamp)) => {
                            self.cancel = Some(stamp);
                            // The deadline bounds the line that tells the
                            // worker too, which it may leave unread.
                            self.kill_within_grace();
                            self.send(&HubToWorker::Control(HubControl::Cancel {})).await;
                            self.stdin = None;
                        }
                        None => controls_open = false,
                    }
                }
                () = sleep_until(self.kill_at), if self.kill_at.is_some() => {
                    worker.kill().await;
                    self.kill_at = None;
                    drain_until = Some(Instant::now() + OUTPUT_DRAIN);
                }
                () = sleep_until(drain_until), if drain_until.is_some() => {
                    if pipes.take().is_none() {
                        break;
                    }
                    drain_until = Some(Instant::now() + OUTPUT_DRAIN);
                }
                (id, reviewed) = async {
                    match &mut reviewing {
                        Some(review) => review.await,
                        None => std::future::pending().await,
                    }
                }, if reviewing.is_some() => {
                    reviewing = None;
                    self.reviewed(id, reviewed).await;
                    if self.stop.is_some() {
                        worker.kill().await;
                        break;
                    }
                }
                // The proxy refused the host itself, so the worker may stay
                // silent.
                () = self.reviews.limit_reached(), if working => {
                    self.blocked();
                    worker.kill().await;
                    break;
                }
                // The next pass of the loop tells the stall clock.
                Ok(()) = waiting.changed(), if working => {}
                () = tokio::time::sleep_until(self.stall.due()), if working => {
                    if self.stalled(worker).await {
                        break;
                    }
                }
            }
        }
        // A worker cut off mid-review may be followed by a salvage turn,
        // whose tools are off.
        self.reviews.end();
    }

    /// Closes the worker's input and gives it [`EXIT_GRACE`] to exit.
    fn close_input(&mut self) {
        self.stdin = None;
        self.kill_within_grace();
    }

    /// Has the worker killed after [`EXIT_GRACE`], or when it was to be
    /// killed already.
    fn kill_within_grace(&mut self) {
        self.kill_at
            .get_or_insert_with(|| Instant::now() + EXIT_GRACE);
    }

    /// Acts on the worker's stall: sends its one steer, or kills it when it
    /// left that unanswered past its wall time. A Run whose login is
    /// rate-limited is killed with no stop, so it ends by the rate limit it
    /// observed and is retried after the pause; any other is stopped as
    /// cancelled.
    ///
    /// Returns whether the worker was killed.
    async fn stalled(&mut self, worker: &mut WorkerProcess) -> bool {
        let logins = &self.scheduler.logins;
        let until = logins.rate_limited_until(self.provider, self.auth);
        match self.stall.fire(self.recorder.state, until).await {
            Fired::Steer(text) => {
                let steer = HubControl::Steer {
                    priority: SteerPriority::Next,
                    text,
                };
                self.send(&HubToWorker::Control(steer)).await;
                self.stall.steer_sent();
                false
            }
            Fired::Cancel => {
                if until.is_none() {
                    let message = "stall_wall_time: the Run sent no event after its reminder and is past its wall time";
                    self.stopped(Stop::Cancelled, "stall_wall_time", message.to_owned());
                }
                worker.kill().await;
                true
            }
        }
    }

    /// Handles one line of the worker's output. After the report only a
    /// second one is a violation: the work is done and its report valid, so
    /// what the worker still prints as it exits does not undo it.
    async fn line(&mut self, line: &str) {
        let message = match WorkerToHub::parse(line) {
            Ok(message) => message,
            Err(violation) if self.report.is_some() => {
                tracing::warn!(run = self.recorder.run.as_str(), %violation, "a line after the report was dropped");
                return;
            }
            Err(violation) => return self.violation(violation.detail),
        };
        if self.report.is_some() {
            return match message {
                WorkerToHub::Report(_) => {
                    self.violation("the report must come only once".to_owned());
                }
                WorkerToHub::Event(event) => self.event(&event.payload).await,
                WorkerToHub::Hello(_) | WorkerToHub::GuardJudge(_) | WorkerToHub::ToolCall(_) => {
                    tracing::warn!(
                        run = self.recorder.run.as_str(),
                        "a request after the report was dropped"
                    );
                }
            };
        }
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
            // The provider served a session that named no login, so what
            // paid for its work is unknown.
            WorkerToHub::Report(_)
                if self
                    .hello
                    .as_ref()
                    .is_some_and(|hello| hello.auth_source == AuthSource::None) =>
            {
                self.mismatched(AuthSource::None);
            }
            WorkerToHub::Report(message) => {
                self.recorder
                    .write(Body::RunReport(Box::new(record::RunReport {
                        run: self.recorder.run.clone(),
                        report: message.report.clone(),
                    })))
                    .await;
                if let Some(steps) = &mut self.steps {
                    steps.reported(&message.report).await;
                }
                self.report = Some(message.report);
            }
        }
    }

    /// Judges the worker's `request` under the Run's profile, records the
    /// decision and answers it; a call sent to review gets `review` at once,
    /// which stops the worker's own time limit for the call, and waits for
    /// its review. A salvage turn and a reviewer Run get every call refused.
    /// Each decision is recorded before the worker reads it.
    async fn judge(&mut self, request: &GuardJudge) {
        let answer = if self.salvage {
            judge::Answer::Ruled(Judgement::Deny {
                refusal: exit::tools_off(&request.tool),
            })
        } else if self.reviewer {
            judge::Answer::Ruled(crate::jail::review::reads_only(request))
        } else {
            judge::answer(request, self.profile)
        };
        let until = Instant::now() + REVIEW_LIMIT;
        let first = self.decisions.judged(request, answer.judgement()).await;
        self.judgement(request.id, first).await;
        if let judge::Answer::Review { rule, tier } = answer {
            self.to_review.push_back(ToReview {
                request: request.clone(),
                rule,
                tier,
                until,
            });
        }
    }

    /// Begins the review of the call that waits longest; `None` when none
    /// does.
    fn next_review(&mut self) -> Option<UnderReview<'a>> {
        let ToReview {
            request,
            rule,
            tier,
            until,
        } = self.to_review.pop_front()?;
        let (reviews, decisions) = (self.reviews, self.decisions);
        Some(Box::pin(async move {
            let reviewed = reviews
                .request(decisions, &request, (rule, tier), until)
                .await;
            (request.id, reviewed)
        }))
    }

    /// Answers the call `id` with what its review decided, under the id it
    /// had before; the review that reaches the reviewer's denial limit stops
    /// the Run.
    async fn reviewed(&mut self, id: u64, reviewed: Answered) {
        self.judgement(id, reviewed.judgement).await;
        if reviewed.blocked {
            self.blocked();
        }
    }

    /// Stops the Run, whose reviewer refused it too often.
    fn blocked(&mut self) {
        self.stopped(
            Stop::Cancelled,
            "reviewer_denial_limit",
            format!(
                "reviewer_denial_limit: the reviewer refused {} too often; the Run is blocked on an operator question",
                self.recorder.run
            ),
        );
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

    /// The login source `accounts.<provider>.auth` names.
    const fn configured_source(&self) -> AuthSource {
        match self.auth {
            LoginAuth::Subscription => AuthSource::Subscription,
            LoginAuth::ApiKey => AuthSource::ApiKey,
        }
    }

    /// Stops the worker, whose session used the login `used` and not the
    /// configured one.
    fn mismatched(&mut self, used: AuthSource) {
        let message = format!(
            "auth_source_mismatch: worker used {}, accounts.{}.auth is {}",
            source_name(used),
            provider_name(self.provider),
            source_name(self.configured_source()),
        );
        self.stopped(Stop::AuthMismatch, "auth_source_mismatch", message);
    }

    /// Checks the hello's login against the configured one, records what
    /// the worker applied and sends the steer line a Codex turn has.
    async fn hello(&mut self, hello: Hello) {
        let configured = self.configured_source();
        // A session with no login goes on to the provider's refusal of it,
        // which ends the Run as an expired login, with its question.
        if hello.auth_source != configured && hello.auth_source != AuthSource::None {
            self.mismatched(hello.auth_source);
            return;
        }
        if let Some(greeted) = &self.greeted {
            // A second hello is refused before it comes here.
            let _ = greeted.set(());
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
    /// pass its cap before its report is stopped, and so is a Codex worker
    /// that needs a turn past its limit.
    async fn event(&mut self, payload: &Value) {
        self.observed.event(payload);
        let logins = &self.scheduler.logins;
        crate::scheduler::login::observe(logins, self.state, self.provider, self.auth, payload)
            .await;
        if self.stop.is_none() && self.report.is_none() && self.observed.past(self.token_cap) {
            let message = format!(
                "token_cap_reached: the Run passed its cap of {} tokens",
                self.token_cap.unwrap_or_default()
            );
            self.stopped(Stop::TokenCap, "token_cap_reached", message);
        }
        if self.stop.is_none()
            && self.report.is_none()
            && let Some(turns) = &mut self.turns
            && turns.event(payload)
        {
            let message = format!(
                "turn_cap_reached: the Run took its limit of {} turns and did not end",
                turns.limit()
            );
            self.stopped(Stop::TurnCap, "turn_cap_reached", message);
        }
        if !self.first_event_seen {
            self.first_event_seen = true;
            self.recorder.phase(RunPhaseName::FirstEvent, None).await;
        }
        let session = match self.provider {
            Provider::Claude => payload.get("session_id"),
            Provider::Codex => payload.pointer("/result/thread/id"),
        };
        // A worker that cannot resume the session it was given opens another.
        if let Some(session) = session.and_then(Value::as_str)
            && self.provider_session.as_deref() != Some(session)
        {
            self.provider_session = Some(session.to_owned());
            self.recorder
                .write(Body::RunSession(RunSession {
                    run: self.recorder.run.clone(),
                    provider_session: session.to_owned(),
                }))
                .await;
        }
        if let Some(session) = session.and_then(Value::as_str)
            && let Some(steps) = &mut self.steps
        {
            steps.opened(session).await;
        }
        if self.provider == Provider::Claude
            && let Some(hello) = &self.hello
        {
            for row in usage::rows(self.recorder.run, hello, payload) {
                self.recorder.write(Body::Usage(row)).await;
            }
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

    /// Writes `line`, newline included, to the worker. A worker whose input
    /// broke cannot be told anything more, so it has [`EXIT_GRACE`] to exit.
    /// One that left the line unread for [`WRITE_GRACE`], which a
    /// `run.error` then names, gets nothing more and works on. A cancel
    /// that comes while the line waits closes the input at once: the line
    /// may be written in part, so no other can follow it.
    async fn write_line(&mut self, line: &[u8]) {
        let Some(mut stdin) = self.stdin.take() else {
            return;
        };
        let given_up = Instant::now() + WRITE_GRACE;
        let deadline = self.kill_at.map_or(given_up, |kill| kill.min(given_up));
        let cancelled = self.cancel.is_some();
        let written = tokio::select! {
            biased;
            written = async {
                stdin.write_all(line).await?;
                stdin.flush().await
            } => written,
            stamp = self.controls.cancelled(), if !cancelled => {
                self.cancel = Some(stamp);
                self.close_input();
                return;
            }
            () = tokio::time::sleep_until(deadline) => {
                if deadline == given_up {
                    let message = format!(
                        "write_timeout: the worker left a line of the hub unread for {} s, so the hub closed its input",
                        WRITE_GRACE.as_secs()
                    );
                    self.recorder.error("write_timeout".to_owned(), message).await;
                }
                return;
            }
        };
        match written {
            Ok(()) => self.stdin = Some(stdin),
            Err(error) => {
                tracing::warn!(run = self.recorder.run.as_str(), %error, "the worker's input broke");
                self.close_input();
            }
        }
    }

    /// Decides how the worker's attempt ended, given its process's
    /// exit status `ended`. A report seals only when every refusal of the
    /// Run was recorded; otherwise the attempt ends `no_report` with the
    /// error `denial_unrecorded`.
    ///
    /// Returns the ending and what the worker left for a later turn.
    async fn ending(self, ended: Ended) -> (Ending, Left) {
        let stop = self
            .stop
            .or_else(|| self.cancel.as_ref().map(|_| Stop::Cancelled));
        // The ending of a worker the hub stopped does not depend on its exit,
        // so its scope is not asked for out-of-memory kills.
        let oom_killed = match &self.oom {
            Some(watch) if ended == Ended::Signal && stop.is_none() => watch.fired().await,
            Some(_) | None => false,
        };
        let exit = Exit::of(ended, oom_killed);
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
            error_output: None,
            commit_refused: false,
            proved: None,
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

/// The process of one worker and, once the hub reaped it, how it exited.
struct WorkerProcess {
    process: Process,
    /// Whether that process is the Linux jail around the worker, as it was
    /// launched, and so not the worker itself.
    jailed: bool,
    /// Its exit status; `None` until it is reaped.
    exited: Option<Ended>,
}

impl Drop for WorkerProcess {
    /// Kills a worker nobody waited for, as when its supervisor panicked:
    /// no other owner would ever end it.
    fn drop(&mut self) {
        if self.exited.is_some() {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Err(error) = group_kill(self.process.id()).status() {
            tracing::warn!(%error, "SIGKILL was not sent to the Run's process group");
        }
        match &mut self.process {
            Process::Program(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            #[cfg(windows)]
            Process::Container { container, .. } => {
                if let Some(container) = container {
                    let _ = container.kill();
                }
            }
        }
    }
}

/// What the launcher started for a worker.
enum Process {
    /// A process of the hub: the jail program on Linux and macOS.
    Program(Child),
    /// A container and the job that holds every process in it. Closing the
    /// job ends them all, and no process id is used for that.
    #[cfg(windows)]
    Container {
        /// The id of the container's first process.
        id: u32,
        /// The container; `None` once it is ended.
        container: Option<Container>,
    },
}

/// A started MXC container.
#[cfg(windows)]
type Container = <eawf_jail::windows::spawn::Mxc as eawf_jail::windows::spawn::Host>::Process;

impl Process {
    /// Returns the process id of the worker.
    fn id(&self) -> u32 {
        match self {
            Self::Program(child) => child.id(),
            #[cfg(windows)]
            Self::Container { id, .. } => *id,
        }
    }

    /// Returns the worker's exit status, `None` while it runs.
    fn exit(&mut self) -> std::io::Result<Option<Ended>> {
        match self {
            Self::Program(child) => Ok(child.try_wait()?.map(Ended::from)),
            #[cfg(windows)]
            Self::Container { container, .. } => match container {
                Some(container) => Ok(container.try_wait()?.map(|code| match code {
                    0 => Ended::Success,
                    _ => Ended::Failure,
                })),
                None => Ok(Some(Ended::Failure)),
            },
        }
    }

    /// Kills every process of a container and closes it, waiting for it at
    /// most [`EXIT_GRACE`]; a program is left alone.
    #[cfg(windows)]
    async fn end_container(&mut self) {
        let Self::Container { id, container } = self else {
            return;
        };
        let Some(mut container) = container.take() else {
            return;
        };
        let ended = tokio::task::spawn_blocking(move || {
            container.kill()?;
            container.wait().map(drop)
        });
        match tokio::time::timeout(EXIT_GRACE, ended).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => {
                tracing::warn!(id, %error, "the Run's container did not end cleanly");
            }
            Ok(Err(error)) => tracing::warn!(id, %error, "the Run's container was not waited for"),
            Err(_) => tracing::warn!(id, "the Run's container is still ending"),
        }
    }
}

impl WorkerProcess {
    /// Returns `child`, just started, as a worker on which every limit
    /// holds.
    fn program(child: Child) -> Started<Self> {
        Started {
            process: Self {
                process: Process::Program(child),
                jailed: false,
                exited: None,
            },
            known_limit: None,
        }
    }

    /// Takes the hub's ends of the worker's input, output and error output.
    /// The caller reads the last from here on, as nothing else empties its
    /// pipe and a worker that fills it would stop.
    ///
    /// # Errors
    ///
    /// Returns why the hub cannot use the streams.
    fn streams(&mut self) -> Result<(WorkerInput, WorkerOutput, WorkerOutput), String> {
        let unpiped = || "the worker's standard streams are not piped".to_owned();
        let text = |error: std::io::Error| error.to_string();
        match &mut self.process {
            Process::Program(child) => {
                let stdin = child.stdin.take().ok_or_else(unpiped)?;
                let stdout = child.stdout.take().ok_or_else(unpiped)?;
                let stderr = child.stderr.take().ok_or_else(unpiped)?;
                Ok((
                    Box::new(ChildStdin::from_std(stdin).map_err(text)?),
                    Box::new(ChildStdout::from_std(stdout).map_err(text)?),
                    Box::new(ChildStderr::from_std(stderr).map_err(text)?),
                ))
            }
            #[cfg(windows)]
            Process::Container { container, .. } => {
                let container = container.as_mut().ok_or_else(unpiped)?;
                let stdin = container.take_stdin().ok_or_else(unpiped)?;
                let stdout = container.take_stdout().ok_or_else(unpiped)?;
                let stderr = container.take_stderr().ok_or_else(unpiped)?;
                Ok((
                    Box::new(bridge_input(stdin).map_err(text)?),
                    Box::new(bridge_output(stdout).map_err(text)?),
                    Box::new(bridge_output(stderr).map_err(text)?),
                ))
            }
        }
    }

    /// Kills the worker with its process tree and reaps it, unless it is
    /// reaped already. The Linux jail ends every process inside it with
    /// its first one, and a Windows container ends as a whole. A seatbelt
    /// jail holds no process tree, so on macOS the whole process group the
    /// worker leads is killed.
    async fn kill(&mut self) {
        if self.exited.is_some() {
            return;
        }
        #[cfg(windows)]
        if matches!(self.process, Process::Container { .. }) {
            // A worker that exited by itself keeps how it did.
            let exited = self.process.exit().ok().flatten();
            return self.reaped(exited.unwrap_or(Ended::Failure)).await;
        }
        // The worker is not reaped, so its id still names its own group.
        #[cfg(target_os = "macos")]
        kill_group(self.process.id()).await;
        // A worker that already exited cannot be killed; the loop reaps it.
        #[cfg_attr(
            not(windows),
            expect(irrefutable_let_patterns, reason = "only Windows has containers")
        )]
        if let Process::Program(child) = &mut self.process {
            let _ = child.kill();
        }
        while self.exited.is_none() {
            match self.process.exit() {
                Ok(Some(ended)) => self.reaped(ended).await,
                Ok(None) => tokio::time::sleep(EXIT_POLL).await,
                Err(_) => self.exited = Some(Ended::Failure),
            }
        }
    }

    /// Records that the worker, reaped this moment, exited with `ended`,
    /// and on macOS kills what is left of its group: what it left behind
    /// when it ended by itself, or a process forked while a kill was
    /// signalling the group. On Windows it ends the worker's container with
    /// what is left in it.
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::unused_async, reason = "the Linux jail left nothing to end")
    )]
    async fn reaped(&mut self, ended: Ended) {
        self.exited = Some(ended);
        #[cfg(target_os = "macos")]
        kill_group(self.process.id()).await;
        #[cfg(windows)]
        self.process.end_container().await;
    }

    /// Waits for the worker to exit, killing it when it outlives
    /// [`EXIT_GRACE`]. On macOS the processes a worker left behind in its
    /// group end with it, and on Windows those in its container, as they do
    /// in the Linux jail.
    ///
    /// Returns its exit status.
    async fn wait(&mut self) -> Ended {
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
            if let Some(ended) = self.exited {
                return ended;
            }
            match self.process.exit() {
                Ok(Some(ended)) => self.reaped(ended).await,
                Ok(None) if Instant::now() < deadline => tokio::time::sleep(EXIT_POLL).await,
                Ok(None) | Err(_) => self.kill().await,
            }
        }
    }
}

/// The bytes the hub's end of a container's stream buffers.
#[cfg(any(windows, all(test, target_os = "linux")))]
const BRIDGE_BYTES: usize = 64 << 10;

/// Returns the hub's end of `pipe`, a worker's output that only a blocking
/// read empties, which a thread of its own does. The thread ends with the
/// pipe, or at the first bytes after the hub dropped its end.
///
/// # Errors
///
/// Returns the error of starting the thread.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn bridge_output(
    mut pipe: impl std::io::Read + Send + 'static,
) -> std::io::Result<tokio::io::DuplexStream> {
    let (hub, mut worker) = tokio::io::duplex(BRIDGE_BYTES);
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("eawf-worker-out".to_owned())
        .spawn(move || {
            let mut chunk = vec![0; 8 << 10];
            while let Ok(count) = pipe.read(&mut chunk)
                && count > 0
                && runtime.block_on(worker.write_all(&chunk[..count])).is_ok()
            {}
        })?;
    Ok(hub)
}

/// Returns the hub's end of `pipe`, a worker's input that takes only
/// blocking writes, which a thread of its own makes. Dropping the end closes
/// the pipe once what it holds is written.
///
/// # Errors
///
/// Returns the error of starting the thread.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn bridge_input(
    mut pipe: impl std::io::Write + Send + 'static,
) -> std::io::Result<tokio::io::DuplexStream> {
    use tokio::io::AsyncReadExt as _;

    let (hub, mut worker) = tokio::io::duplex(BRIDGE_BYTES);
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("eawf-worker-in".to_owned())
        .spawn(move || {
            let mut chunk = vec![0; 8 << 10];
            while let Ok(count) = runtime.block_on(worker.read(&mut chunk))
                && count > 0
                && pipe.write_all(&chunk[..count]).is_ok()
                && pipe.flush().is_ok()
            {}
        })?;
    Ok(hub)
}

/// Sends SIGKILL to the process group `leader` leads, `leader` being the
/// process id of a worker the launcher started as the leader of a group of
/// its own: never 0, and never the hub's group, whose id no new process is
/// given while the hub lives.
///
/// Call it before the worker is reaped, or right after and never later.
/// While the group holds a process, its id is given to no other. Once the
/// worker is reaped and its group is empty, the id is free: `kill` then
/// finds no such group, and only a new group given that id between the two
/// calls could be hit, which a later call would make likelier.
#[cfg(target_os = "macos")]
async fn kill_group(leader: u32) {
    let mut kill = tokio::process::Command::from(group_kill(leader));
    if let Err(error) = kill.status().await {
        tracing::warn!(leader, %error, "SIGKILL was not sent to the Run's process group");
    }
}

/// Returns the command that sends SIGKILL to the process group `leader`
/// leads.
#[cfg(target_os = "macos")]
fn group_kill(leader: u32) -> std::process::Command {
    use std::process::Stdio;

    let mut kill = eawf_layout::process::command("/bin/kill");
    kill.args(["-KILL", "--"])
        .arg(format!("-{leader}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    kill
}

/// The hub's end of a worker's pipe, which the hub can close while another
/// process still holds the worker's end. Dropping the sender [`cuttable`]
/// returned cuts it: a read then takes what the pipe already holds and
/// ends, and a write that cannot go on fails, in whichever task it waits.
struct Cuttable<T> {
    pipe: T,
    sender_gone: oneshot::Receiver<Infallible>,
    cut: bool,
}

/// Returns `pipe` with the sender whose drop cuts it.
fn cuttable<T>(pipe: T) -> (Cuttable<T>, oneshot::Sender<Infallible>) {
    let (sender, sender_gone) = oneshot::channel();
    let cuttable = Cuttable {
        pipe,
        sender_gone,
        cut: false,
    };
    (cuttable, sender)
}

impl<T> Cuttable<T> {
    /// Returns whether the pipe is cut, and wakes `context` when it is.
    fn poll_cut(&mut self, context: &mut Context<'_>) -> bool {
        self.cut = self.cut || Pin::new(&mut self.sender_gone).poll(context).is_ready();
        self.cut
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Cuttable<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let read = Pin::new(&mut self.pipe).poll_read(context, buffer);
        if read.is_pending() && self.poll_cut(context) {
            return Poll::Ready(Ok(()));
        }
        read
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Cuttable<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let written = Pin::new(&mut self.pipe).poll_write(context, bytes);
        if written.is_pending() && self.poll_cut(context) {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        written
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(context)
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
        AuthSource::None => "none",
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

pub(crate) const fn store_activity(activity: Activity) -> record::Activity {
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
    use std::sync::atomic::AtomicBool;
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

    use eawf_model::keys::{ProjectCode, RunKey};
    use eawf_model::run::{RunBinding, RunRecord};
    use eawf_model::status::RunStatus;
    use eawf_store::log::NewRecord;
    use eawf_store::record::{
        Body, EntityCreated, EntityRow, LoginAuth, RequestStamp, RunKind, RunOpen, RunSession,
        RunStatusSet,
    };

    use super::{
        Containment, Ended, Launcher, NotLaunchable, Recorder, RunFolders, WorkerProgram, Workers,
        Writable, bridge_input, bridge_output, cli_run_paths, codex_script, cuttable,
        fresh_gate_home, gate_jail, link_codex_login, run_jail, run_sandbox, with_path,
    };
    use crate::ops::Call;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::{Hub, HubParts};
    use crate::transport::PeerIdentity;
    use crate::worker::packet::{self, Change, LeftFile, Packet};

    pub(crate) type TestResult = Result<(), Box<dyn Error>>;

    /// The branch the fixture's main checkout has checked out.
    const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

    /// The one Task of the fixture.
    pub(crate) const TASK: &str = "ABC-0001";

    /// The packet of [`TASK`] once an earlier Run left the new files `left`
    /// in its worktree.
    pub(crate) fn packet(left: &[&str]) -> Result<String, Box<dyn Error>> {
        let new = |path: &&str| LeftFile {
            path: (*path).to_owned(),
            change: Change::New,
        };
        Ok(packet::render(&Packet {
            task: &TASK.parse()?,
            title: "Do the work",
            intent: "The work.",
            criteria: &[],
            gates: &[],
            write_claims: &[],
            in_batch: false,
            left: &packet::Left::Files(left.iter().map(new).collect()),
            lost: None,
            reason: None,
            jail: None,
        })?)
    }

    /// The project of the fixture's repository.
    const PROJECT: &str = "ABC";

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

    /// Makes the managed repository of the project `code` in `base`.
    ///
    /// Returns its main checkout and its registry entry.
    fn managed(base: &Path, code: &str) -> Result<(PathBuf, RepoEntry), Box<dyn Error>> {
        let main = base.join(code);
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
        // The hub's git reads the configuration of whoever runs the tests;
        // a hook folder set there must not reach the fixture.
        let hooks = main.join(".git").join("hooks");
        git(
            &main,
            &["config", "core.hooksPath", &hooks.to_string_lossy()],
        )?;
        let repo = repo_at(&main);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
        )?;
        fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: code.parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Ok((main, entry))
    }

    /// A hub over one managed repository `ABC` holding the Task
    /// `ABC-0001`, whose Runs launch `launcher` with the jail off, on the
    /// production provider list, with the `claude` on the workers' `PATH`
    /// certified, under the user layer `user_layer`.
    pub(crate) struct Fixture {
        _root: TempDir,
        pub(crate) main: PathBuf,
        pub(crate) hub: Arc<Hub>,
        /// The project of the repository.
        project: ProjectCode,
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
            let (main, entry) = managed(&base, PROJECT)?;
            let mut registry = Registry::default();
            registry.repos.insert(PROJECT.to_owned(), entry);
            let home = base.join("hub");
            fs::create_dir_all(&home)?;
            registry.write(&home.join(REGISTRY_FILE))?;

            let operator = base.join("operator");
            fs::create_dir_all(&operator)?;
            // Every process of the user shares its systemd scopes, which
            // recovery stops by instance and Run.
            let instance = Instance::parse(&format!("wrk-{}", std::process::id()))?;
            let identity = Identity::running(instance.clone(), home.clone());
            let user = User {
                system: System::host(),
                env: [("EAWF_HOME", home)].into_iter().collect::<Env>(),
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
            fs::write(&workers.claude_token, "made-up-token")?;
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
                project: PROJECT.parse()?,
            };
            fixture.create_task().await?;
            Ok(fixture)
        }

        /// Registers another managed repository, of the project `code`, with
        /// this fixture's hub.
        ///
        /// Returns its fixture, holding its Task number 1.
        pub(crate) async fn beside(&self, code: &str) -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            let (main, entry) = managed(&fs::canonicalize(root.path())?, code)?;
            self.hub
                .registry
                .update(|registry| {
                    registry.repos.insert(code.to_owned(), entry);
                    Ok(())
                })
                .map_err(|refusal| format!("{refusal:?}"))?;
            let fixture = Self {
                _root: root,
                main,
                hub: Arc::clone(&self.hub),
                project: code.parse()?,
            };
            fixture.create_task().await?;
            Ok(fixture)
        }

        /// The Task the fixture holds: number 1 of its project.
        pub(crate) fn task(&self) -> String {
            format!("{}-0001", self.project)
        }

        /// Creates the Task the fixture holds.
        async fn create_task(&self) -> TestResult {
            let task = self.task();
            let urn = Urn::new(UrnTarget::Entity {
                workspace: self.project.as_str().parse()?,
                project: self.project.clone(),
                repository: self.project.as_str().parse()?,
                key: EntityKey::Task(task.parse()?),
            })?;
            let created = self
                .call(
                    "domain.task.create",
                    json!({
                        "urn": urn.to_string(),
                        "expected_revision": 0,
                        "idempotency_key": "task",
                        "actor": "operator:OP-0001",
                        "spec": {"key": task, "title": "Do the work", "intent": "The work."},
                    }),
                )
                .await?;
            if created["status"] != "ok" {
                return Err(format!("the Task was not created: {created}").into());
            }
            Ok(())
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

        /// Dispatches the Task under `key` and returns the answer.
        pub(crate) async fn dispatch(&self, key: &str) -> Result<Value, Box<dyn Error>> {
            self.call(
                "runtime.task.dispatch",
                json!({"task": self.task(), "idempotency_key": key}),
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
                let text = fs::read_to_string(entry?.path())?;
                // The writer may be in the middle of the last line.
                let whole = text.rfind('\n').map_or("", |end| &text[..end]);
                for line in whole.lines() {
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

        /// Reads the admission queue of the repository.
        pub(crate) async fn queue(&self) -> Result<Value, Box<dyn Error>> {
            self.call("runtime.dispatch.queue.read", json!({})).await
        }

        /// The Run home of `run`.
        pub(crate) fn run_home(&self, run: &str) -> PathBuf {
            self.hub
                .workers
                .runs
                .join(format!("{}-{run}", self.project))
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
    async fn runs_of_two_repositories_with_one_key_both_complete() -> TestResult {
        // The worker shows the other one its home, then works on once both
        // are there, so the two Runs live at the same time.
        let root = tempfile::tempdir()?;
        let meet = fs::canonicalize(root.path())?;
        let script = format!(
            r#"echo "$HOME" > '{0}/'$$
i=0; while [ "$(ls '{0}' | wc -l)" -lt 2 ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done
exec "$0" report"#,
            meet.display()
        );
        let one = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        let two = one.beside("DEF").await?;

        let (first, second) = (one.run().await?, two.run().await?);
        assert_eq!(first, second, "Run keys count per repository");
        assert_eq!(*one.hub.workers.live_runs().borrow(), 2, "both are live");
        for (fixture, run) in [(&one, &first), (&two, &second)] {
            let ended = fixture.ended(run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
        }
        let mut homes = Vec::new();
        for home in fs::read_dir(&meet)? {
            homes.push(fs::read_to_string(home?.path())?);
        }
        assert_eq!(homes.len(), 2, "{homes:?}");
        assert_ne!(homes[0], homes[1], "each Run has a home of its own");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_in_a_deep_hub_home_is_served_on_a_short_socket_until_it_ends() -> TestResult {
        let fixture = Fixture::with(scenario("sleep")?, SUBSCRIPTION, |workers| {
            workers.runs = workers.runs.join("h".repeat(120));
        })
        .await?;

        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
            .await?;

        let home = fixture.run_home(&run);
        let socket = super::proxy_socket(&home, super::PROXY_SOCKET);
        assert!(!socket.starts_with(&home), "{}", socket.display());
        std::os::unix::net::UnixStream::connect(&socket)?;
        let folder = socket.parent().ok_or("no folder")?;
        assert_eq!(folder.parent(), Some(Path::new("/var/tmp")));
        let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(folder)?.permissions());
        assert_eq!(mode & 0o777, 0o700);

        // A hub that is killed leaves the socket for the Run's end to remove.
        fs::write(folder.join("left"), "")?;
        fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(fixture.ended(&run).await?["status"], "CANCELLED");
        assert!(!folder.exists(), "{} stays", folder.display());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_proxy_socket_leaves_its_run_home_only_when_its_path_is_too_long() -> TestResult {
        let name = super::home_name(&"ABCDEFGHIJKLMNOP".parse()?, &"RUN-00000001".parse()?);
        // With `proxy.sock` the first path is 103 bytes long, the longest
        // that fits, and the second 104.
        let fits = Path::new(&("/".to_owned() + &"h".repeat(61))).join(&name);
        let long = Path::new(&("/".to_owned() + &"h".repeat(62))).join(&name);
        assert_eq!(fits.join(super::PROXY_SOCKET).as_os_str().len(), 103);
        let socket = |home| super::proxy_socket(home, super::PROXY_SOCKET);
        assert_eq!(socket(&fits), fits.join(super::PROXY_SOCKET));
        let short = socket(&long);
        assert!(short.starts_with("/var/tmp"), "{}", short.display());
        std::os::unix::net::SocketAddr::from_pathname(&short)?;
        let next = long.with_file_name(name.replace("00000001", "00000002"));
        assert_ne!(socket(&next), short, "each Run has its own");
        // The gate's longer name leaves a home the Run's socket still fits
        // in, and never meets the Run's socket.
        let gate = |home| super::proxy_socket(home, super::GATE_PROXY_SOCKET);
        assert!(gate(&fits).starts_with("/var/tmp"));
        assert_eq!(gate(&long).parent(), short.parent());
        assert_ne!(gate(&long), short);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_whose_short_socket_folder_is_open_to_others_is_refused() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            workers.runs = workers.runs.join("h".repeat(120));
        })
        .await?;
        let socket = super::proxy_socket(&fixture.run_home("RUN-00000001"), super::PROXY_SOCKET);
        let folder = socket.parent().ok_or("no folder")?;
        fs::create_dir(folder)?;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o777))?;

        let run = fixture.run().await?;
        let ended = fixture.ended(&run).await?;

        assert_eq!(run, "RUN-00000001");
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors[0]["code"], "jail_unavailable", "{errors:?}");
        assert!(fixture.of("run.session", &run)?.is_empty(), "a worker ran");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_home_that_became_a_link_is_not_handed_to_the_retry() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let workers = &fixture.hub.workers;
        let (from, to): (RunKey, RunKey) = ("RUN-00000001".parse()?, "RUN-00000002".parse()?);
        let operator = fixture.main.with_file_name("elsewhere");
        fs::create_dir(&operator)?;
        fs::create_dir_all(fixture.run_home(from.as_str()))?;
        std::os::unix::fs::symlink(&operator, fixture.run_home(from.as_str()).join("home"))?;

        assert!(!workers.hand_over_home(&fixture.project, &from, &to).await);

        assert!(!fixture.run_home(from.as_str()).exists());
        assert!(!fixture.run_home(to.as_str()).join("home").exists());
        assert!(operator.is_dir(), "the folder the link names stays");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_reaches_the_run_of_its_own_repository() -> TestResult {
        let one = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
        let two = one.beside("DEF").await?;
        let (first, second) = (one.run().await?, two.run().await?);
        assert_eq!(first, second, "Run keys count per repository");
        for (fixture, run) in [(&one, &first), (&two, &second)] {
            fixture
                .wait_for("run.phase", run, |phase| phase["phase"] == "hello")
                .await?;
        }

        let cancel = json!({"control": "cancel"});
        let answer = one.control(&first, cancel.clone(), "cancel").await?;
        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        assert!(!one.run_home(&first).exists(), "its home goes with it");
        assert!(two.run_home(&second).exists(), "the other home stays");
        let queue = two.queue().await?;
        assert_eq!(queue["runs"][0]["status"], "RUNNING", "{queue}");
        let mut live = one.hub.workers.live_runs();
        tokio::time::timeout(RECORD_WAIT, live.wait_for(|count| *count == 1)).await??;

        let answer = two.control(&second, cancel, "cancel").await?;
        assert_eq!(answer["status"], "CANCELLED", "{answer}");
        assert!(!two.run_home(&second).exists(), "its home goes with it");
        Ok(())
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
    async fn hello_with_no_login_ends_login_expired() -> TestResult {
        let fixture = Fixture::new(scenario("no_login")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "login_expired", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert!(
            errors
                .iter()
                .all(|error| error["code"] != "auth_source_mismatch"),
            "{errors:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_with_no_login_refuses_a_report() -> TestResult {
        let fixture = Fixture::new(scenario("no_login_report")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "auth_mismatch", "{ended}");
        assert_eq!(fixture.of("run.report", &run)?.len(), 0);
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
    async fn usage_of_the_result_is_recorded_as_one_reading() -> TestResult {
        let fixture = Fixture::new(scenario("usage")?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        fixture.ended(&run).await?;

        let usage = fixture.of("usage", &run)?;
        assert_eq!(usage.len(), 1, "{usage:?}");
        assert_eq!(usage[0]["input_tokens"], 3000);
        assert_eq!(usage[0]["output_tokens"], 1500);
        assert_eq!(usage[0]["model"], "fake-model");
        assert_eq!(usage[0]["is_cumulative"], false);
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
    async fn run_sandbox_renders_the_run_folders_worktree_credential_and_proxy_port() -> TestResult
    {
        use eawf_jail::credential::Credential;
        use eawf_jail::macos::{Limits, Workspace};
        use std::os::unix::fs::symlink;

        let fixture = Fixture::with(scenario("report")?, ON_CODEX, |workers| {
            let store = workers.operator_home.join(".codex");
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("auth.json"), "{}").unwrap();
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let mut start = crate::ops::dispatch::start_for(
            &fixture.hub,
            &state,
            &TASK.parse()?,
            run.clone(),
            true,
        )
        .await
        .map_err(|no_start| format!("{no_start:?}"))?;
        let workers = &fixture.hub.workers;
        let folders = RunFolders::create(&workers.runs, &"ABC".parse()?, &run)?;
        let tree = eawf_git::worktree::ensure(
            &fixture.main,
            &repo_at(&fixture.main).worktree("abc-0001"),
            &start.task,
        )?;
        // A toolchain folder and the login file named through a link, as
        // macOS names its temporary folder.
        let base = fixture.main.parent().ok_or("no parent")?;
        let link = base.join("link");
        symlink(base, &link)?;
        fs::create_dir_all(base.join("tools"))?;
        let mut program = start.program.clone();
        program.folders = vec![link.join("tools")];
        let login = workers.operator_home.join(".codex/auth.json");
        let credential = Credential::Codex {
            file: link.join("operator/.codex/auth.json"),
        };

        let sandbox = run_sandbox(
            &link.join("ABC"),
            &Writable::of(&folders, &tree)?,
            &start,
            &credential,
            &program,
            49_152,
        );

        let run_dir = fixture.run_home(run.as_str());
        assert_eq!(sandbox.run, run);
        assert_eq!(sandbox.run_home, run_dir.join("home"));
        assert_eq!(sandbox.run_tmp, run_dir.join("tmp"));
        assert_eq!(sandbox.toolchain_cache, run_dir.join("cache"));
        assert_eq!(sandbox.main_checkout, fixture.main);
        assert_eq!(
            sandbox.workspace,
            Workspace::Worktree {
                path: repo_at(&fixture.main).worktree("abc-0001"),
                git_admin: fixture.main.join(".git/worktrees/abc-0001"),
            }
        );
        start.activity = eawf_jail::activity::Activity::Review;
        let writable = Writable::of(&folders, &tree)?;
        let review = run_sandbox(
            &fixture.main,
            &writable,
            &start,
            &credential,
            &program,
            49_152,
        );
        assert_eq!(
            review.workspace,
            Workspace::ReadOnlyWorktree {
                path: repo_at(&fixture.main).worktree("abc-0001"),
                git_admin: fixture.main.join(".git/worktrees/abc-0001"),
            }
        );
        assert_eq!(sandbox.toolchain_dirs, [base.join("tools")]);
        assert_eq!(sandbox.credential, Credential::Codex { file: login });
        assert_eq!(sandbox.limits, Limits { tasks_max: 1024 });
        assert_eq!(sandbox.proxy_port, 49_152);

        let profile = sandbox.profile();
        let network: Vec<&str> = profile
            .lines()
            .filter(|line| line.contains("(allow network"))
            .collect();
        assert_eq!(
            network,
            ["(allow network-outbound (remote ip \"localhost:49152\"))"]
        );
        let env = sandbox.env(&workers.env)?;
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            assert_eq!(
                env.get(std::ffi::OsStr::new(name))
                    .and_then(|url| url.to_str()),
                Some("http://127.0.0.1:49152"),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn codex_login_is_linked_once_and_nothing_in_its_place_is_replaced() -> TestResult {
        use eawf_jail::credential::{Credential, Provider};
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let root = fs::canonicalize(root.path())?;
        let (home, store) = (root.join("home"), root.join("store"));
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&store)?;
        let login = store.join("login.json");
        fs::write(&login, "the login")?;
        // The operator's own auth.json is a link too.
        let named = root.join("auth.json");
        symlink(&login, &named)?;
        let credential = Credential::Codex { file: named };
        let link = home.join("auth.json");

        link_codex_login(&home, &Credential::ApiKey(Provider::Codex))?;
        assert!(!link.exists(), "an API key login makes no link");

        for worker in ["first", "second"] {
            link_codex_login(&home, &credential)?;
            assert_eq!(fs::read_link(&link)?, login, "the {worker} worker");
        }
        assert_eq!(fs::read_to_string(&link)?, "the login");

        fs::remove_file(&link)?;
        fs::write(&link, "the Run's own file")?;
        let refused = link_codex_login(&home, &credential).map_err(|error| error.kind());
        assert_eq!(refused, Err(ErrorKind::AlreadyExists));
        assert_eq!(fs::read_to_string(&link)?, "the Run's own file");

        fs::remove_file(&link)?;
        symlink(&store, &link)?;
        let refused = link_codex_login(&home, &credential).map_err(|error| error.kind());
        assert_eq!(refused, Err(ErrorKind::AlreadyExists));
        assert_eq!(fs::read_link(&link)?, store, "another link stays");

        let missing = link_codex_login(&root.join("none"), &credential);
        assert_eq!(
            missing.map_err(|error| error.kind()),
            Err(ErrorKind::NotFound)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn known_limit_is_one_run_error_row_and_no_status() -> TestResult {
        use eawf_jail::windows::spawn::{JOB_PLAN, KnownLimit};

        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000009".parse()?;
        let recorder = Recorder {
            state: &state,
            run: &run,
            limited: AtomicBool::new(false),
        };
        let before = fixture.records()?.len();

        recorder.known_limit(None).await;
        assert_eq!(fixture.records()?.len(), before, "no limit writes nothing");

        let limit = KnownLimit::JobLimits {
            plan: JOB_PLAN,
            reason: "denied".to_owned(),
        };
        recorder.known_limit(Some(&limit)).await;
        // The Run's log opens with a segment record that names no Run.
        let about: Vec<Value> = fixture
            .records()?
            .into_iter()
            .filter(|record| record["data"]["run"] == run.as_str())
            .collect();
        assert_eq!(about.len(), 1, "one record and no run.status: {about:?}");
        let [row] = fixture
            .of("run.error", run.as_str())?
            .try_into()
            .map_err(|rows| format!("{rows:?}"))?;
        assert_eq!(row["code"], "known_limit", "{row}");
        assert_eq!(row["class"], "hub", "{row}");
        assert_eq!(row["message"], json!(limit.message()), "{row}");
        Ok(())
    }

    /// A launcher whose first worker runs the shell line `first` and then
    /// ends at its turn cap, and whose later workers report. Each worker
    /// adds a line to `launches`.
    fn capped_first(launches: &Path, first: &str) -> Result<Launcher, Box<dyn Error>> {
        let script = format!(
            "echo launch >> \"$1\"; if [ $(wc -l < \"$1\") -gt 1 ]; then exec \"$0\" report; fi; {{ {first}; }} && exec \"$0\" error_max_turns"
        );
        Ok(Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                fake_worker()?.into_os_string(),
                launches.as_os_str().to_owned(),
            ],
            folders: Vec::new(),
            contract: None,
        }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_with_two_launches_has_one_known_limit_row() -> TestResult {
        use eawf_jail::windows::spawn::{JOB_PLAN, KnownLimit};

        let root = tempfile::tempdir()?;
        let launches = root.path().join("launches");
        let limit = KnownLimit::JobLimits {
            plan: JOB_PLAN,
            reason: "denied".to_owned(),
        };
        let forced = limit.clone();
        let fixture = Fixture::with(
            capped_first(&launches, ":")?,
            SUBSCRIPTION,
            move |workers| workers.forced_limit = Some(forced),
        )
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(ended["salvaged"], true, "{ended}");
        assert_eq!(fs::read_to_string(&launches)?.lines().count(), 2);
        let rows: Vec<Value> = fixture
            .of("run.error", &run)?
            .into_iter()
            .filter(|row| row["code"] == "known_limit")
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["message"], json!(limit.message()));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_run_has_a_known_limit_row_of_its_own() -> TestResult {
        use eawf_jail::windows::spawn::{JOB_PLAN, KnownLimit};

        let fixture = Fixture::with(scenario("crash")?, SUBSCRIPTION, |workers| {
            workers.forced_limit = Some(KnownLimit::JobLimits {
                plan: JOB_PLAN,
                reason: "denied".to_owned(),
            });
        })
        .await?;
        let first = fixture.run().await?;
        fixture.ended(&first).await?;
        let retry = "RUN-00000002";
        fixture.ended(retry).await?;

        assert_eq!(fixture.of("run.open", retry)?[0]["retry_of"], first);
        for run in [first.as_str(), retry] {
            let rows = fixture.of("run.error", run)?;
            let limits = rows.iter().filter(|row| row["code"] == "known_limit");
            assert_eq!(limits.count(), 1, "{run}: {rows:?}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folder_swapped_for_a_link_refuses_the_second_launch() -> TestResult {
        for (name, folder) in [
            ("home", "$HOME"),
            ("tmp", "$TMPDIR"),
            ("cache", "$(dirname \"$CARGO_HOME\")"),
            ("abc-0001", "$PWD"),
        ] {
            let root = tempfile::tempdir()?;
            let launches = root.path().join("launches");
            let target = fs::canonicalize(root.path())?.join("operator");
            fs::create_dir_all(&target)?;
            fs::write(target.join("login"), "the login")?;
            let swap = format!(
                "f=\"{folder}\" && case \"$f\" in */ABC-RUN-*|*/abc-0001) ;; *) false;; esac && cd / && mv \"$f\" \"$f.aside\" && ln -s '{}' \"$f\"",
                target.display()
            );
            let fixture = Fixture::new(capped_first(&launches, &swap)?, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "FAILED", "{name}: {ended}");
            assert_eq!(
                fs::read_to_string(&launches)?.lines().count(),
                1,
                "{name}: no second worker started"
            );
            let errors = fixture.of("run.error", &run)?;
            assert!(
                errors.iter().any(|error| {
                    error["code"] == "jail_unavailable"
                        && error["message"].as_str().is_some_and(|message| {
                            message.contains(&format!("/{name} is no longer the folder"))
                        })
                }),
                "{name}: {errors:?}"
            );
            assert!(!fixture.run_home(&run).exists(), "{name}");
            assert_eq!(fs::read_to_string(target.join("login"))?, "the login");
            assert_eq!(fs::read_dir(&target)?.count(), 1, "{name}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cache_folder_the_first_worker_made_anew_serves_the_second() -> TestResult {
        let root = tempfile::tempdir()?;
        let launches = root.path().join("launches");
        let anew = "f=\"$(dirname \"$CARGO_HOME\")\" && rmdir \"$f\" && mkdir \"$f\"";
        let fixture = Fixture::new(capped_first(&launches, anew)?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;

        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(ended["salvaged"], true, "{ended}");
        assert_eq!(fs::read_to_string(&launches)?.lines().count(), 2);
        assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
        Ok(())
    }

    #[test]
    fn a_launch_opens_only_the_folders_the_hub_made() -> TestResult {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let (target, run) = (base.join("operator"), "RUN-00000001".parse()?);
        fs::create_dir_all(&target)?;
        // The hub home itself may be named through a link.
        fs::create_dir_all(base.join("real"))?;
        symlink(base.join("real"), base.join("hub"))?;
        for name in ["home", "tmp", "cache", "tree", "admin"] {
            let runs = base.join("hub").join(name);
            let tree = eawf_git::worktree::TaskWorktree {
                path: runs.join("tree"),
                branch: "feature/abc-0001".to_owned(),
                git_dir: runs.join("admin"),
            };
            fs::create_dir_all(&tree.path)?;
            fs::create_dir_all(&tree.git_dir)?;
            let folders = RunFolders::create(&runs, &"ABC".parse()?, &run)?;
            let writable = Writable::of(&folders, &tree)?;
            let real = base.join("real").join(name);
            assert_eq!(writable.tmp, real.join("ABC-RUN-00000001/tmp"));
            assert_eq!(writable.worktree, tree.path, "the path the worker is told");

            let folder = match name {
                "tree" => tree.path.clone(),
                "admin" => tree.git_dir.clone(),
                name => folders.dir.join(name),
            };
            fs::remove_dir(&folder)?;
            symlink(&target, &folder)?;
            // A hub that restarted creates the folders again.
            let folders = RunFolders::create(&runs, &"ABC".parse()?, &run)?;
            let refused = Writable::of(&folders, &tree);
            assert!(
                matches!(
                    &refused,
                    Err(eawf_jail::LaunchError::JailUnavailable { reason, .. })
                        if reason.contains(&format!("/{name} is no longer"))
                ),
                "{name}: {refused:?}"
            );

            fs::remove_file(&folder)?;
            assert!(Writable::of(&folders, &tree).is_err(), "{name} is missing");
            fs::write(&folder, "")?;
            assert!(Writable::of(&folders, &tree).is_err(), "{name} is a file");
        }
        Ok(())
    }

    #[test]
    fn a_link_left_for_a_file_the_hub_writes_is_removed_and_not_followed() -> TestResult {
        use std::os::unix::fs::symlink;

        type Write = fn(&Path) -> std::io::Result<()>;
        let writes: [(&str, Write); 2] = [
            ("config.toml", |home| {
                crate::worker::codex::session::write_home(home, LoginAuth::ApiKey)
            }),
            ("claude-settings.json", |home| {
                crate::worker::cli::argv::write_settings(home, eawf_jail::Backend::Bwrap).map(drop)
            }),
        ];
        for (name, write) in writes {
            let root = tempfile::tempdir()?;
            let (home, target) = (root.path().join("home"), root.path().join("target"));
            fs::create_dir_all(&home)?;
            fs::write(&target, "the operator's")?;
            symlink(&target, home.join(name))?;

            write(&home)?;

            assert_eq!(fs::read_to_string(&target)?, "the operator's");
            assert!(!fs::symlink_metadata(home.join(name))?.is_symlink());
            write(&home)?;
            fs::remove_file(home.join(name))?;
            fs::create_dir(home.join(name))?;
            assert!(write(&home).is_err(), "a folder stays");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_put_in_place_during_claude_auth_status_is_not_followed() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        let bin = fs::canonicalize(root.path())?;
        let target = bin.join("target");
        fs::write(&target, "the operator's")?;
        let claude = bin.join("claude");
        // Stands for a process an earlier worker left, which acts while the
        // hub waits for claude.
        fs::write(
            &claude,
            format!(
                "#!/bin/sh\n\
                 settings=\"$CLAUDE_CONFIG_DIR/claude-settings.json\"\n\
                 if [ \"$1\" = auth ]; then\n\
                   /bin/ln -s '{target}' \"$settings\"\n\
                   echo '{{\"authMethod\":\"claude.ai\"}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ -L \"$settings\" ]; then kind=link; else kind=file; fi\n\
                 echo $kind > '{seen}'\n",
                target = target.display(),
                seen = bin.join("seen").display()
            ),
        )?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| {
            workers.env.insert("PATH".into(), bin.clone().into());
        })
        .await?;
        let run = fixture.run().await?;
        fixture.ended(&run).await?;

        assert_eq!(fs::read_to_string(&target)?, "the operator's");
        assert_eq!(fs::read_to_string(bin.join("seen"))?, "file\n");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_first_dispatches_share_one_jail_check_and_the_hub_works_on() -> TestResult {
        use eawf_jail::windows::probe::WorkFolder;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const PATIENCE: Duration = Duration::from_secs(20);
        let probes = Arc::new(AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let counted = Arc::clone(&probes);
        let present = std::env::current_exe()?;
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, move |workers| {
            workers.confinement = Confinement::Jail;
            workers.bwrap = present;
            workers.containment =
                Containment::probing(Arc::new(move |_: &Path, _: &WorkFolder| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let _ = released.lock().unwrap().recv_timeout(PATIENCE * 3);
                    Err(eawf_jail::LaunchError::JailUnavailable {
                        backend: eawf_jail::Backend::Mxc,
                        reason: "the slow check failed".to_owned(),
                    })
                }));
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;

        let during = async {
            while probes.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The check still runs, and the repository takes a mutation.
            let free = tokio::time::timeout(PATIENCE, state.mutating()).await;
            assert!(free.is_ok(), "no dispatch holds the guard while it waits");
            drop(free);
            let running = probes.load(Ordering::SeqCst);
            // Time for the second dispatch to join the one check.
            tokio::time::sleep(Duration::from_millis(200)).await;
            release.send(())?;
            Ok::<usize, Box<dyn Error>>(running)
        };
        let (first, second, running) =
            tokio::join!(fixture.dispatch("one"), fixture.dispatch("two"), during);

        assert_eq!(running?, 1);
        for answer in [first?, second?] {
            assert_eq!(codes(&answer), ["jail_unavailable"], "{answer}");
            assert!(answer.to_string().contains("the slow check failed"));
        }
        assert_eq!(probes.load(Ordering::SeqCst), 1, "both shared one check");

        // A failure is not kept: the next dispatch checks again.
        release.send(())?;
        let third = fixture.dispatch("three").await?;
        assert_eq!(codes(&third), ["jail_unavailable"], "{third}");
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_drive_that_passed_is_checked_once_and_a_hidden_one_each_time() -> TestResult {
        use std::sync::Mutex;

        use eawf_jail::windows::probe::{FolderKind, WorkFolder, one_per_drive};

        let probes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&probes);
        let check = Containment::probing(Arc::new(move |_: &Path, folder: &WorkFolder| {
            seen.lock().unwrap().push(folder.drive());
            if folder.drive() == 'C' {
                return Ok(());
            }
            Err(eawf_jail::LaunchError::JailUnavailable {
                backend: eawf_jail::Backend::Mxc,
                reason: "drive D: is hidden".to_owned(),
            })
        }));
        let folders = one_per_drive([
            (FolderKind::Repository, r"D:\ABC".into()),
            (FolderKind::DataFolder, r"C:\hub".into()),
        ])?;
        assert!(check.refusal('C').is_some(), "nothing passed yet");
        for _ in 0..2 {
            check.check(Path::new(""), folders.clone()).await;
            assert_eq!(check.refusal('C'), None);
            let refusal = check.refusal('D').ok_or("the hidden drive passed")?;
            assert!(refusal.contains("drive D: is hidden"), "{refusal}");
        }
        let mut probed = probes.lock().unwrap().clone();
        probed.sort_unstable();
        assert_eq!(probed, ['C', 'D', 'D']);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_drives_are_checked_at_the_same_time_and_outlive_their_caller() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use eawf_jail::windows::probe::{FolderKind, WorkFolder, one_per_drive};

        let probes = Arc::new(AtomicUsize::new(0));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        let counted = Arc::clone(&probes);
        let check = Containment::probing(Arc::new(move |_: &Path, _: &WorkFolder| {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(60));
            Ok(())
        }));
        let folders = one_per_drive([
            (FolderKind::Repository, r"D:\ABC".into()),
            (FolderKind::DataFolder, r"C:\hub".into()),
        ])?;

        let both = async {
            while probes.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            () = check.check(Path::new(""), folders.clone()) => return Err("no probe waited".into()),
            both = tokio::time::timeout(Duration::from_secs(20), both) => {
                assert!(both.is_ok(), "the second drive waited for the first");
            }
        }

        // The caller is gone and its probes still run: the next one joins.
        release.send(())?;
        release.send(())?;
        check.check(Path::new(""), folders).await;
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!((check.refusal('C'), check.refusal('D')), (None, None));
        Ok(())
    }

    /// Workers whose jail check counts the drives it probes in `probed` and
    /// refuses `D:`.
    fn hide_drive_d(workers: &mut Workers, probed: &Arc<std::sync::Mutex<Vec<char>>>) {
        let probed = Arc::clone(probed);
        workers.confinement = Confinement::Jail;
        workers.containment = Containment::probing(Arc::new(
            move |_: &Path, folder: &eawf_jail::windows::probe::WorkFolder| {
                probed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(folder.drive());
                if folder.drive() == 'C' {
                    return Ok(());
                }
                Err(eawf_jail::LaunchError::JailUnavailable {
                    backend: eawf_jail::Backend::Mxc,
                    reason: "drive D: is hidden".to_owned(),
                })
            },
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_is_refused_when_any_drive_the_run_works_on_is_hidden() -> TestResult {
        use std::os::unix::fs::symlink;

        for on_d in ["the worktrees", "the hub home"] {
            let probed = Arc::default();
            let present = std::env::current_exe()?;
            let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
                hide_drive_d(workers, &probed);
                workers.bwrap = present;
                if on_d == "the hub home" {
                    let home = workers.operator_home.with_file_name("drive-d").join("hub");
                    fs::create_dir_all(&home).unwrap();
                    workers.runs = home.join("runs");
                }
            })
            .await?;
            if on_d == "the worktrees" {
                let trees = fixture.main.with_file_name("drive-d").join("trees");
                fs::create_dir_all(&trees)?;
                let link = repo_at(&fixture.main).worktree("any");
                symlink(&trees, link.parent().ok_or("no parent")?)?;
            }

            let answer = fixture.dispatch("dispatch").await?;

            assert_eq!(codes(&answer), ["jail_unavailable"], "{on_d}: {answer}");
            assert!(answer.to_string().contains("drive D: is hidden"), "{on_d}");
            let mut probed = probed.lock().unwrap().clone();
            probed.sort_unstable();
            assert_eq!(probed, ['C', 'D'], "{on_d}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_task_and_a_replay_wait_for_no_jail_check() -> TestResult {
        use std::os::unix::fs::symlink;

        let probed = Arc::default();
        let present = std::env::current_exe()?;
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            hide_drive_d(workers, &probed);
            workers.bwrap = present;
        })
        .await?;

        let unknown = fixture
            .call(
                "runtime.task.dispatch",
                json!({"task": "ABC-0999", "idempotency_key": "unknown"}),
            )
            .await?;
        assert_eq!(codes(&unknown), ["identity_not_found"], "{unknown}");
        assert_eq!(*probed.lock().unwrap(), Vec::<char>::new());

        // The program in place of bwrap is none, so the Run fails.
        let run = fixture.run().await?;
        fixture.ended(&run).await?;
        // The worktrees move to a drive no check passed.
        let trees = repo_at(&fixture.main).worktree("any");
        let trees = trees.parent().ok_or("no parent")?;
        let moved = fixture.main.with_file_name("drive-d");
        fs::create_dir_all(&moved)?;
        fs::create_dir_all(trees)?;
        fs::rename(trees, moved.join("trees"))?;
        symlink(moved.join("trees"), trees)?;

        let again = fixture.dispatch("dispatch").await?;

        assert_eq!(again["run"], run.as_str(), "{again}");
        assert_eq!(again["replayed"], true, "{again}");
        assert_eq!(*probed.lock().unwrap(), ['C']);
        Ok(())
    }

    #[test]
    fn the_hub_path_is_found_under_any_case_of_its_name() {
        let env = |pairs: &[(&str, &str)]| -> HubEnv {
            pairs
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect()
        };
        let path = |env: HubEnv| env.get(std::ffi::OsStr::new("PATH")).cloned();
        assert_eq!(
            path(with_path(env(&[("Path", "tools"), ("Other", "x")]))),
            Some("tools".into())
        );
        let both = env(&[("PATH", "first"), ("Path", "second")]);
        assert_eq!(path(with_path(both)), Some("first".into()));
        assert_eq!(path(with_path(env(&[("PATHEXT", ".EXE")]))), None);
        assert!(with_path(HubEnv::new()).is_empty());
    }

    #[test]
    fn an_npm_codex_on_windows_is_named_as_a_script_the_jail_cannot_start() -> TestResult {
        let root = tempfile::tempdir()?;
        let (empty, npm) = (root.path().join("empty"), root.path().join("npm"));
        fs::create_dir_all(&empty)?;
        fs::create_dir_all(&npm)?;
        let path = std::env::join_paths([Path::new("npm"), &empty, &npm])?;
        let env: HubEnv = [("PATH".into(), path)].into_iter().collect();
        assert_eq!(codex_script(&HubEnv::new()), None);
        assert_eq!(codex_script(&env), None);

        let script = npm.join("codex.cmd");
        fs::write(&script, "")?;
        assert_eq!(codex_script(&env), Some(script.clone()));
        // A relative folder that holds the script: a worker started
        // elsewhere would not find it there.
        let up: PathBuf = std::env::current_dir()?
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        let relative = up.join(fs::canonicalize(&npm)?.strip_prefix("/")?);
        assert!(relative.join("codex.cmd").is_file());
        let path = std::env::join_paths([&relative])?;
        let env: HubEnv = [("PATH".into(), path)].into_iter().collect();
        assert_eq!(codex_script(&env), None);
        let message = NotLaunchable::CodexScript {
            shim: script.clone(),
        }
        .to_string();
        assert!(message.starts_with("driver_not_certified: "), "{message}");
        for part in [&*script.to_string_lossy(), "codex.exe", "PATH"] {
            assert!(message.contains(part), "{part}: {message}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridged_streams_carry_every_byte_and_close_with_their_other_end() -> TestResult {
        use std::io::{Read as _, Write as _};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let limit = Duration::from_secs(10);
        // More than the bridge and the pipe hold together.
        let sent = vec![b'x'; 1 << 20];

        let (output, mut worker_out) = std::io::pipe()?;
        let mut hub = bridge_output(output)?;
        let bytes = sent.clone();
        let writer = std::thread::spawn(move || worker_out.write_all(&bytes));
        let mut read = Vec::new();
        tokio::time::timeout(limit, hub.read_to_end(&mut read)).await??;
        assert!(read == sent, "{} bytes", read.len());
        writer.join().map_err(|_| "the writer panicked")??;

        let (mut worker_in, input) = std::io::pipe()?;
        let mut hub = bridge_input(input)?;
        let reader = std::thread::spawn(move || {
            let mut read = Vec::new();
            worker_in.read_to_end(&mut read).map(|_| read)
        });
        tokio::time::timeout(limit, hub.write_all(&sent)).await??;
        drop(hub);
        let read = reader.join().map_err(|_| "the reader panicked")??;
        assert!(read == sent, "{} bytes", read.len());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cut_bridge_ends_the_hub_side_while_the_worker_side_stays_open() -> TestResult {
        use std::io::Write as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (output, mut worker_out) = std::io::pipe()?;
        let (_worker_in, input) = std::io::pipe()?;
        let (mut hub_out, output_cut) = cuttable(bridge_output(output)?);
        let (mut hub_in, input_cut) = cuttable(bridge_input(input)?);
        worker_out.write_all(b"last line\n")?;
        let mut line = [0; 10];
        hub_out.read_exact(&mut line).await?;
        assert_eq!(&line, b"last line\n");

        drop((output_cut, input_cut));

        let limit = Duration::from_secs(10);
        let ended = tokio::time::timeout(limit, hub_out.read_to_end(&mut Vec::new())).await??;
        assert_eq!(ended, 0);
        let refused = tokio::time::timeout(limit, async {
            loop {
                if let Err(error) = hub_in.write_all(&[b'x'; 4096]).await {
                    return error.kind();
                }
            }
        });
        assert_eq!(refused.await?, std::io::ErrorKind::BrokenPipe);
        Ok(())
    }

    #[tokio::test]
    async fn cut_pipe_gives_what_it_holds_then_ends_and_refuses_a_stuck_write() -> TestResult {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (hub, mut worker) = tokio::io::duplex(16);
        let (mut hub, sender) = cuttable(hub);
        worker.write_all(b"last line\n").await?;
        hub.write_all(&[b'x'; 16]).await?;
        let stuck = tokio::time::timeout(Duration::from_millis(50), hub.write_all(b"x")).await;
        assert!(stuck.is_err(), "a write waits while the pipe is full");

        drop(sender);

        let mut read = String::new();
        hub.read_to_string(&mut read).await?;
        assert_eq!(read, "last line\n");
        assert_eq!(hub.read(&mut [0; 1]).await?, 0, "it stays ended");
        let refused = hub.write_all(b"x").await.map_err(|error| error.kind());
        assert_eq!(refused, Err(std::io::ErrorKind::BrokenPipe));
        Ok(())
    }

    #[tokio::test]
    async fn cut_pipes_end_the_task_of_a_driver_session() -> TestResult {
        use tokio::io::AsyncReadExt as _;

        let (output, mut program_out) = tokio::io::duplex(64);
        let (input, mut program_in) = tokio::io::duplex(64);
        let ((output, output_cut), (input, input_cut)) = (cuttable(output), cuttable(input));
        let run = crate::worker::codex::session::CodexRun {
            run: "RUN-00000001".parse()?,
            auth: LoginAuth::Subscription,
            model: "gpt-6.1-sol".to_owned(),
            effort: "high".to_owned(),
            cwd: PathBuf::from("tree"),
            prompt: "work".to_owned(),
            developer_instructions: String::new(),
        };
        let (mut hub_out, hub_in) = crate::worker::codex::session::attach(run, output, input);

        drop((output_cut, input_cut));

        let ended = Duration::from_secs(10);
        tokio::time::timeout(ended, hub_out.read_to_end(&mut Vec::new())).await??;
        // The program sees both its pipes closed, so no task holds them.
        tokio::time::timeout(ended, program_in.read_to_end(&mut Vec::new())).await??;
        let closed = tokio::time::timeout(ended, async {
            while tokio::io::AsyncWriteExt::write(&mut program_out, b"x")
                .await
                .is_ok()
            {}
        });
        assert!(closed.await.is_ok());
        drop(hub_in);
        Ok(())
    }

    /// A worker that is the shell script `script`, whose `$0` is the fake
    /// worker.
    pub(crate) fn shell_worker(script: &str) -> Result<Launcher, Box<dyn Error>> {
        Ok(Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec!["-c".into(), script.into(), fake_worker()?.into_os_string()],
            folders: Vec::new(),
            contract: None,
        }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_ends_while_a_process_outside_its_group_holds_its_output() -> TestResult {
        let launcher = shell_worker(r#"setsid sleep 45 & exec "$0" report"#)?;
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let started = tokio::time::Instant::now();
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;

        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(fixture.of("run.report", &run)?.len(), 1);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(30), "the Run took {took:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_ends_while_a_process_it_left_never_stops_writing() -> TestResult {
        // The worker reports and exits; the process it leaves fills the
        // output with lines of the protocol, so the pipe is never empty.
        let launcher = shell_worker(
            r#""$0" report; setsid yes '{"kind":"event","payload":{"type":"noise"}}' &"#,
        )?;
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let started = tokio::time::Instant::now();
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;

        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(20), "the Run took {took:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_ends_a_worker_that_closed_its_input() -> TestResult {
        let launcher = shell_worker(r#"exec < /dev/null; "$0" no_report; exec sleep 45"#)?;
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |data| data["phase"] == "first_event")
            .await?;
        fixture
            .control(&run, json!({"control": "interrupt"}), "interrupt")
            .await?;

        let cancel = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;

        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        Ok(())
    }

    /// The shell lines of a worker that greets, asks for so many eawf
    /// tools that the hub's answers fill its input, and reads none. It
    /// makes the file `full` in the folder `$1` once its input takes no
    /// byte more.
    const DEAF: &str = r#"
exec 3<&0
"$0" no_report < /dev/null 2> /dev/null | head -n 1
i=0
while [ $i -lt 1000 ]; do
  i=$((i + 1))
  printf '{"kind":"tool.call","id":%s,"operation":"question.read","params":{}}\n' "$i"
done
while printf x | dd of=/dev/fd/3 oflag=nonblock conv=nocreat,notrunc bs=1 count=1 2> /dev/null; do :; done
: > "$1/full"
"#;

    /// The shell lines of a worker that greets, reads its input to its end
    /// and then makes the file `closed` in the folder `$1`: by then the hub
    /// has set when it kills the worker.
    const TOLD: &str = r#"
"$0" no_report < /dev/null 2> /dev/null | head -n 1
cat > /dev/null
: > "$1/closed"
"#;

    /// A Run of a shell worker on a clock that stands still from before its
    /// dispatch, so the supervisor's waits pass only when the test moves the
    /// clock, however long the worker, a real process, takes. Needs a
    /// current-thread runtime.
    struct Stopped {
        fixture: Fixture,
        run: String,
        /// The folder the worker makes its marks in, its `$1`.
        marks: TempDir,
        state: Arc<crate::repo_state::RepoState>,
        _still: std::sync::mpsc::Sender<()>,
    }

    impl Stopped {
        /// Dispatches a Run whose worker is `sh` with `script`, under the
        /// user layer `layer`.
        async fn run(script: &str, layer: &str) -> Result<Self, Box<dyn Error>> {
            Self::with(script, layer, |_| ()).await
        }

        /// [`Stopped::run`] with the workers changed by `adjust`.
        async fn with(
            script: &str,
            layer: &str,
            adjust: impl FnOnce(&mut Workers),
        ) -> Result<Self, Box<dyn Error>> {
            let marks = tempfile::tempdir()?;
            let launcher = Launcher::Program(WorkerProgram {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!("echo $$ > \"$1/pid\"\n{script}").into(),
                    fake_worker()?.into_os_string(),
                    marks.path().as_os_str().to_owned(),
                ],
                folders: Vec::new(),
                contract: None,
            });
            let fixture = Fixture::with(launcher, layer, adjust).await?;
            let still = crate::scheduler::queue::testing::stop_clock();
            let run = fixture.run().await?;
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            Ok(Self {
                fixture,
                run,
                marks,
                state,
                _still: still,
            })
        }

        /// Waits until the worker made the mark `name`.
        async fn marked(&self, name: &str) {
            standing(|| self.marks.path().join(name).exists()).await;
        }

        /// Waits until a record of `kind` is written that `select` accepts.
        async fn recorded(&self, kind: &str, select: impl Fn(&Value) -> bool) {
            let written = || self.fixture.of(kind, &self.run).unwrap_or_default();
            standing(|| written().iter().any(&select)).await;
        }

        /// Waits until the hub has acted on every record written so far and
        /// has set the deadlines of its next waits, which it takes from the
        /// clock. A record can be read before it is synced, and the hub goes
        /// on only once it is, so a clock moved at the sight of a record
        /// could move before the hub looks at it.
        ///
        /// Records are answered in the order they were queued, so the answer
        /// to a record of the test's own says that all before it are
        /// answered. Two such records with none between them say that the hub
        /// answered to the first by writing nothing more.
        async fn settled(&self) -> TestResult {
            let mut last = None;
            loop {
                let own = self
                    .state
                    .submit(NewRecord {
                        actor: "hub".to_owned(),
                        body: eawf_store::record::Body::Notice(eawf_store::record::Notice {
                            key: "settled".to_owned(),
                            code: "settled".to_owned(),
                            text: String::new(),
                            subject: None,
                            cleared: true,
                        }),
                    })?
                    .await?;
                ready_tasks_run().await;
                if last.is_some_and(|last: u64| last + 1 == own.seq) {
                    return Ok(());
                }
                last = Some(own.seq);
            }
        }

        /// Moves the stopped clock by `time` and waits until the hub acted
        /// on it.
        async fn passes(&self, time: Duration) -> TestResult {
            tokio::time::advance(time).await;
            self.settled().await
        }

        /// How many stalls are recorded so far.
        fn stalls(&self) -> Result<usize, Box<dyn Error>> {
            Ok(self.fixture.of("run.stall", &self.run)?.len())
        }

        /// The entry of the worker in `/proc`.
        fn worker(&self) -> Result<PathBuf, Box<dyn Error>> {
            let pid = fs::read_to_string(self.marks.path().join("pid"))?;
            Ok(PathBuf::from("/proc").join(pid.trim()))
        }

        /// Sends the Run a cancel, whose answer is still to come.
        fn cancel(&self) -> Result<super::Sending, Box<dyn Error>> {
            cancelling(&self.fixture, &self.run)
        }
    }

    /// Sends `run` a cancel under the key `late-cancel`, whose answer is
    /// still to come.
    fn cancelling(fixture: &Fixture, run: &str) -> Result<super::Sending, Box<dyn Error>> {
        let stamp = RequestStamp {
            operation: "runtime.run.control.request".to_owned(),
            idempotency_key: "late-cancel".to_owned(),
            digest: format!("sha256:{}", "0".repeat(64)).try_into()?,
        };
        fixture
            .hub
            .workers
            .send(
                &run.parse()?,
                &"ABC".parse()?,
                &stamp,
                eawf_model::runtime_ops::RunControl::Cancel,
            )
            .map_err(|not_sent| format!("the cancel was not sent: {not_sent:?}").into())
    }

    /// Lets every task of the current-thread runtime that is ready run to its
    /// next wait. One turn does that for a task; the others are for the tasks
    /// it wakes.
    async fn ready_tasks_run() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn cancel_of_a_worker_that_reads_nothing_takes_the_normal_time() -> TestResult {
        let deaf = Stopped::run(&format!("{DEAF}exec sleep 600"), SUBSCRIPTION).await?;
        deaf.marked("full").await;
        // The hub now waits for the worker to read an answer.
        deaf.settled().await?;
        let worker = deaf.worker()?;

        let sending = deaf.cancel()?;

        deaf.settled().await?;
        let last = Duration::from_millis(100);
        deaf.passes(super::EXIT_GRACE - last).await?;
        assert!(!is_dead(&worker), "killed before the grace ended");
        deaf.passes(last + TICK).await?;
        standing(|| is_dead(&worker)).await;
        tokio::time::resume();
        assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
        assert!(deaf.fixture.of("run.error", &deaf.run)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_line_left_unread_is_named_in_a_run_error_and_the_run_goes_on() -> TestResult {
        let script = format!(
            r#"{DEAF}while [ ! -e "$1/go" ]; do sleep 0.02; done
"$0" report < /dev/null | tail -n +2"#
        );
        let deaf = Stopped::run(&script, SUBSCRIPTION).await?;
        deaf.marked("full").await;
        deaf.settled().await?;

        let last = Duration::from_millis(100);
        deaf.passes(super::WRITE_GRACE - last).await?;
        assert!(deaf.fixture.of("run.error", &deaf.run)?.is_empty());
        deaf.passes(last + TICK).await?;
        deaf.recorded("run.error", |_| true).await;

        tokio::time::resume();
        fs::write(deaf.marks.path().join("go"), "")?;
        let ended = deaf.fixture.ended(&deaf.run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let errors = deaf.fixture.of("run.error", &deaf.run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "write_timeout");
        let message = errors[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains("60 s"), "{message}");
        Ok(())
    }

    /// A Run whose worker closed its input after its hello and runs on, once
    /// the hub's answer to its tool call met the closed input.
    struct BrokenInput {
        fixture: Fixture,
        run: String,
        /// The entry of the worker in `/proc`.
        worker: PathBuf,
        _marks: TempDir,
    }

    /// Lets the hub's tasks run, on a clock that stands still, until `ready`
    /// holds. Only the test runner's limit ends the wait, as a loaded machine
    /// takes any time.
    async fn standing(mut ready: impl FnMut() -> bool) {
        while !ready() {
            std::thread::sleep(Duration::from_millis(2));
            tokio::task::yield_now().await;
        }
    }

    /// Runs `work` on the [`BrokenInput`] with the clock standing still
    /// since before its input broke. Needs a current-thread runtime.
    async fn with_broken_input<T>(
        work: impl AsyncFnOnce(BrokenInput) -> Result<T, Box<dyn Error>>,
    ) -> Result<T, Box<dyn Error>> {
        let marks = tempfile::tempdir()?;
        let pid = marks.path().join("pid");
        let script = format!(
            r#"echo $$ > '{}'
"$0" no_report < /dev/null 2> /dev/null | head -n 1
exec < /dev/null
printf '{{"kind":"tool.call","id":1,"operation":"question.read","params":{{}}}}\n'
exec sleep 600"#,
            pid.display()
        );
        let fixture = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        let (log, _guard) = Log::start();
        let _still = crate::scheduler::queue::testing::stop_clock();
        let run = fixture.run().await?;
        standing(|| log.text().contains("the worker's input broke")).await;
        let worker = PathBuf::from("/proc").join(fs::read_to_string(pid)?.trim());
        work(BrokenInput {
            fixture,
            run,
            worker,
            _marks: marks,
        })
        .await
    }

    /// A timer fires at the first whole millisecond after its deadline.
    const TICK: Duration = Duration::from_millis(1);

    /// Whether the process with the `/proc` entry `worker` is gone, or ended
    /// and is not reaped yet.
    fn is_dead(worker: &Path) -> bool {
        fs::read_to_string(worker.join("stat")).map_or(true, |stat| stat.contains(") Z "))
    }

    #[tokio::test]
    async fn broken_input_worker_is_killed_after_the_exit_grace() -> TestResult {
        with_broken_input(async |broken| {
            let last = Duration::from_millis(100);
            tokio::time::advance(super::EXIT_GRACE - last).await;
            ready_tasks_run().await;
            assert!(!is_dead(&broken.worker), "killed before the grace ended");

            // The clock moves no further, so only the kill at the end of the
            // grace ends the worker.
            tokio::time::advance(last + TICK).await;
            standing(|| is_dead(&broken.worker)).await;

            tokio::time::resume();
            let ended = broken.fixture.ended(&broken.run).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            assert_eq!(ended["exit_class"], "crash", "{ended}");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn broken_input_leaves_the_run_open_to_a_cancel() -> TestResult {
        with_broken_input(async |broken| {
            let half = super::EXIT_GRACE / 2;
            tokio::time::advance(half).await;
            let sending = cancelling(&broken.fixture, &broken.run)?;
            ready_tasks_run().await;

            // The cancel gives the worker no more time than it had.
            tokio::time::advance(half + TICK).await;
            standing(|| is_dead(&broken.worker)).await;

            tokio::time::resume();
            assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
            let ended = broken.fixture.ended(&broken.run).await?;
            assert_eq!(ended["exit_class"], "cancelled", "{ended}");
            assert_eq!(ended["request"]["idempotency_key"], "late-cancel");
            Ok(())
        })
        .await
    }

    /// `SUBSCRIPTION` with the shortest stall mark the settings take.
    const STALLS_SOON: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n[providers.claude]\nstall_seconds = 60\n";

    /// `SUBSCRIPTION` with a wall time as short as the settings take, and a
    /// stall mark at that same time.
    const STALLS_AT_WALL: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n[providers.claude]\nstall_seconds = 300\nwall_seconds = 300\n";

    #[tokio::test]
    async fn run_that_stalls_past_its_wall_time_goes_on_when_it_answers_the_reminder() -> TestResult
    {
        let script = r#"
"$0" no_report < /dev/null 2> /dev/null | head -n 1
while [ ! -e "$1/go" ]; do sleep 0.02; done
printf '{"kind":"event","payload":{"type":"noise"}}\n'
exec sleep 600"#;
        let worker = Stopped::run(script, STALLS_AT_WALL).await?;
        worker
            .recorded("run.phase", |data| data["phase"] == "hello")
            .await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(301)).await?;
        standing(|| worker.stalls().is_ok_and(|stalls| stalls >= 1)).await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(298)).await?;
        assert_eq!(
            worker.stalls()?,
            1,
            "cancelled before the reminder's time ended"
        );

        fs::write(worker.marks.path().join("go"), "")?;
        worker
            .recorded("run.phase", |data| data["phase"] == "first_event")
            .await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(298)).await?;
        assert_eq!(worker.stalls()?, 1, "the answer did not end the silence");
        worker.passes(Duration::from_secs(3)).await?;
        standing(|| worker.stalls().is_ok_and(|stalls| stalls >= 2)).await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(298)).await?;
        assert_eq!(worker.stalls()?, 2, "cancelled with the second reminder");
        worker.passes(Duration::from_secs(3)).await?;
        standing(|| worker.stalls().is_ok_and(|stalls| stalls >= 3)).await;

        tokio::time::resume();
        let ended = worker.fixture.ended(&worker.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        Ok(())
    }

    /// The worker fills its own input, so the reminder waits for
    /// `WRITE_GRACE` and is given up.
    #[tokio::test]
    async fn run_that_stalls_has_its_time_from_when_the_unread_reminder_was_given_up() -> TestResult
    {
        let script = r#"
exec 3<&0
"$0" no_report < /dev/null 2> /dev/null | head -n 1
for size in 4096 1; do
  while printf "%${size}s" x | dd of=/dev/fd/3 oflag=nonblock conv=nocreat,notrunc bs="$size" count=1 2> /dev/null; do :; done
done
: > "$1/full"
exec sleep 600"#;
        let worker = Stopped::run(script, STALLS_AT_WALL).await?;
        worker.marked("full").await;
        worker
            .recorded("run.phase", |data| data["phase"] == "hello")
            .await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(301)).await?;
        standing(|| worker.stalls().is_ok_and(|stalls| stalls >= 1)).await;
        worker.settled().await?;
        worker.passes(super::WRITE_GRACE + TICK).await?;
        worker
            .recorded("run.error", |data| data["code"] == "write_timeout")
            .await;
        worker.settled().await?;
        worker.passes(Duration::from_secs(298)).await?;
        assert_eq!(worker.stalls()?, 1, "the wait to write counted as silence");
        worker.passes(Duration::from_secs(3)).await?;
        standing(|| worker.stalls().is_ok_and(|stalls| stalls >= 2)).await;

        tokio::time::resume();
        let ended = worker.fixture.ended(&worker.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_worker_that_stays_silent_is_not_stalled() -> TestResult {
        let silent = Stopped::run(&format!("{TOLD}exec sleep 600"), STALLS_SOON).await?;
        silent
            .recorded("run.phase", |data| data["phase"] == "hello")
            .await;
        silent.settled().await?;
        // The stall mark at 60 s falls between the cancel and the kill.
        silent.passes(Duration::from_secs(54)).await?;

        let sending = silent.cancel()?;

        silent.marked("closed").await;
        let past_the_mark = Duration::from_secs(7);
        silent.passes(past_the_mark).await?;
        let worker = silent.worker()?;
        assert!(!is_dead(&worker), "killed before the grace ended");
        silent
            .passes(super::EXIT_GRACE - past_the_mark + TICK)
            .await?;
        standing(|| is_dead(&worker)).await;
        tokio::time::resume();
        assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
        assert!(silent.fixture.of("run.stall", &silent.run)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn lines_after_the_report_give_the_worker_no_more_time_to_exit() -> TestResult {
        let script = r#"
exec 3<&0
"$0" report
{ cat <&3 > /dev/null; : > "$1/closed"; } &
while echo noise; do sleep 0.02; done"#;
        let (log, _guard) = Log::start();
        let noisy = Stopped::run(script, SUBSCRIPTION).await?;
        // The hub closes the input as it sets when it kills the worker.
        noisy.marked("closed").await;
        let worker = noisy.worker()?;
        let dropped = || log.text().matches("a line after the report").count();

        let half = super::EXIT_GRACE / 2;
        noisy.passes(half).await?;
        let before = dropped();
        standing(|| dropped() > before + 2).await;
        assert!(!is_dead(&worker), "killed before the grace ended");
        noisy.passes(half + TICK).await?;
        standing(|| is_dead(&worker)).await;

        tokio::time::resume();
        let ended = noisy.fixture.ended(&noisy.run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        Ok(())
    }

    #[tokio::test]
    async fn a_killed_worker_whose_output_stays_open_ends_after_the_output_drain() -> TestResult {
        // The process left behind holds the output until the test ends.
        let script = format!(
            r#"setsid sh -c 'while [ -e "$0/pid" ]; do sleep 0.05; done' "$1" &
{TOLD}exec sleep 600"#
        );
        let left = Stopped::run(&script, SUBSCRIPTION).await?;
        left.recorded("run.phase", |data| data["phase"] == "hello")
            .await;
        left.settled().await?;
        let worker = left.worker()?;

        let sending = left.cancel()?;

        left.marked("closed").await;
        left.passes(super::EXIT_GRACE + TICK).await?;
        // The hub asks on its clock whether the killed worker is gone.
        standing(|| is_dead(&worker)).await;
        while worker.exists() {
            left.passes(super::EXIT_POLL).await?;
        }
        let last = Duration::from_millis(100);
        left.passes(super::OUTPUT_DRAIN - last).await?;
        let still = *sending.status.borrow();
        assert_eq!(still, RunStatus::Running, "the output was cut too early");
        left.passes(last + TICK).await?;
        tokio::time::resume();
        assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn tokens_past_the_cap_after_the_report_change_nothing() -> TestResult {
        let script = r#""$0" report
printf '{"kind":"event","payload":{"type":"assistant","message":{"usage":{"input_tokens":5000,"output_tokens":1}}}}\n'"#;
        let layer = format!("{SUBSCRIPTION}[dispatch]\nhelper_max_tokens = 4000\n");
        let late = Stopped::run(script, &layer).await?;
        late.marked("pid").await;
        late.recorded("run.report", |_| true).await;
        let worker = late.worker()?;
        // The worker exits by itself, as its grace does not pass.
        standing(|| is_dead(&worker)).await;
        tokio::time::resume();

        let ended = late.fixture.ended(&late.run).await?;

        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(ended.get("exit_class"), None, "{ended}");
        assert_eq!(late.fixture.of("run.launch", &late.run)?.len(), 1);
        assert!(late.fixture.of("run.error", &late.run)?.is_empty());
        Ok(())
    }

    /// The Run that retries the first one of a fixture.
    const RETRY: &str = "RUN-00000002";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_takes_over_the_home_its_session_lives_in() -> TestResult {
        let script = r#"if [ -e "$HOME/session" ]; then exec "$0" report; fi
: > "$HOME/session"
exec "$0" crash"#;
        let fixture = Fixture::new(shell_worker(script)?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let retried = fixture.ended(RETRY).await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");
        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        let open = fixture.of("run.open", RETRY)?;
        assert_eq!(open[0]["session_ref"], "fake-session", "{open:?}");
        for run in [&run, RETRY] {
            assert!(!fixture.run_home(run).exists(), "{run}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_of_a_task_that_moved_on_is_not_retried() -> TestResult {
        let root = tempfile::tempdir()?;
        let go = root.path().join("go");
        let script = format!(
            r#"while [ ! -e '{}' ]; do sleep 0.02; done; exec "$0" crash"#,
            go.display()
        );
        let fixture = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        state
            .submit(eawf_store::log::NewRecord {
                actor: "hub".to_owned(),
                body: eawf_store::record::Body::TaskStatus(eawf_store::record::TaskStatusSet {
                    task: fixture.task().parse()?,
                    status: eawf_model::status::TaskStatus::Cancelled,
                    request: None,
                }),
            })?
            .await?;
        fs::write(&go, "")?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");
        let mut live = fixture.hub.workers.live_runs();
        live.wait_for(|live| *live == 0).await?;

        assert!(fixture.of("run.open", RETRY)?.is_empty());
        assert!(!fixture.run_home(&run).exists(), "its home goes");
        Ok(())
    }

    /// Asserts that `answer` refuses a dispatch for the Run `run`.
    fn refused_for(answer: &Value, run: &str) {
        assert_eq!(codes(answer), ["child_scope_active"], "{answer}");
        let error = &answer["errors"][0];
        assert_eq!(error["entity_ref"], run, "{answer}");
        let remedy = error["remediation"].as_str().unwrap_or_default();
        assert!(
            remedy.contains(&format!("eawf run cancel {run}")),
            "{remedy}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_with_a_live_run_takes_no_second_dispatch() -> TestResult {
        let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;

        let (one, two) = tokio::join!(fixture.dispatch("one"), fixture.dispatch("two"));

        let (one, two) = (one?, two?);
        let run = "RUN-00000001";
        let (won, lost, key) = if one["run"] == run {
            (one, two, "one")
        } else {
            (two, one, "two")
        };
        assert_eq!(won["run"], run, "{won}");
        refused_for(&lost, run);
        refused_for(&fixture.dispatch("three").await?, run);
        assert_eq!(fixture.dispatch(key).await?["replayed"], true);

        fixture
            .control(run, json!({"control": "cancel"}), "cancel")
            .await?;
        assert_eq!(fixture.dispatch("four").await?["run"], RETRY);
        Ok(())
    }

    /// The Run has ended while its retry is not written yet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_right_after_a_crash_does_not_come_before_the_retry() -> TestResult {
        let marks = tempfile::tempdir()?;
        let script = format!(
            r#"if [ -e '{0}' ]; then exec "$0" sleep; fi
: > '{0}'
exec "$0" crash"#,
            marks.path().join("first").display()
        );
        let fixture = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        let run = fixture.run().await?;
        let mut again = 0;

        // Dispatches in a row, so one of them meets the time between the
        // end of the Run and the record of its retry.
        let answer = loop {
            again += 1;
            let answer = fixture.dispatch(&format!("again-{again}")).await?;
            let refused = &answer["errors"][0]["entity_ref"];
            if *refused != run.as_str() {
                break answer;
            }
        };

        refused_for(&answer, RETRY);
        assert_eq!(fixture.of("run.status", &run)?.len(), 2);
        fixture
            .control(RETRY, json!({"control": "cancel"}), "cancel")
            .await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_without_the_home_of_its_session_starts_a_new_one() -> TestResult {
        let marks = tempfile::tempdir()?;
        let script = format!(
            r#"if [ -e '{0}' ]; then exec "$0" report; fi
: > '{0}'
rm -rf "$HOME"
exec "$0" crash"#,
            marks.path().join("first").display()
        );
        let fixture = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        fixture.run().await?;

        let retried = fixture.ended(RETRY).await?;

        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        let open = fixture.of("run.open", RETRY)?;
        assert_ne!(open[0]["session_ref"], "fake-session", "{open:?}");
        Ok(())
    }

    fn worker_process(script: &str) -> Result<super::WorkerProcess, Box<dyn Error>> {
        let child = eawf_layout::process::command("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .spawn()?;
        Ok(super::WorkerProcess::program(child).process)
    }

    #[tokio::test]
    async fn a_killed_worker_did_not_exit_with_success() -> TestResult {
        let mut worker = worker_process("exec sleep 45")?;
        worker.kill().await;
        assert_eq!(worker.wait().await, Ended::Signal);
        Ok(())
    }

    #[tokio::test]
    async fn a_worker_that_exited_before_its_kill_keeps_how_it_exited() -> TestResult {
        for (script, ended) in [("exit 0", Ended::Success), ("exit 3", Ended::Failure)] {
            let mut worker = worker_process(script)?;
            // A process that ended stays a zombie, state Z, until the hub
            // reaps it.
            let stat = format!("/proc/{}/stat", worker.process.id());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !fs::read_to_string(&stat)?.contains(") Z ") {
                assert!(std::time::Instant::now() < deadline, "{script} runs on");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            worker.kill().await;
            assert_eq!(worker.wait().await, ended, "{script}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_worker_is_killed_and_reaped() -> TestResult {
        let worker = worker_process("exec sleep 45")?;
        let entry = PathBuf::from(format!("/proc/{}", worker.process.id()));
        assert!(entry.exists());
        drop(worker);
        assert!(!entry.exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stray_line_after_the_report_leaves_the_run_completed() -> TestResult {
        for stray in [
            r#"echo 'npm notice'"#,
            r#"printf '{"kind":"tool.call","id":9,"operation":"question.read","params":{}}\n'"#,
            r#""$0" report < /dev/null 2> /dev/null | head -n 1"#,
        ] {
            let launcher = shell_worker(&format!(r#""$0" report; {stray}"#))?;
            let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;

            assert_eq!(ended["status"], "COMPLETED", "{stray}: {ended}");
            assert!(fixture.of("run.error", &run)?.is_empty(), "{stray}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_report_is_a_protocol_violation() -> TestResult {
        let launcher = shell_worker(r#""$0" report; "$0" report | tail -n 1"#)?;
        let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;

        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "protocol_violation", "{ended}");
        assert_eq!(fixture.of("run.report", &run)?.len(), 1);
        Ok(())
    }

    /// A reviewer whose review panics in the supervisor that asked for it.
    #[derive(Debug)]
    struct Panicking;

    impl crate::jail::review::Reviewer for Panicking {
        fn review<'a>(
            &'a self,
            _hub: &'a Arc<Hub>,
            _state: &'a Arc<crate::repo_state::RepoState>,
            _run: crate::jail::review::ReviewerRun,
        ) -> crate::jail::review::Reviewing<'a> {
            Box::pin(async { std::panic::resume_unwind(Box::new("the review broke")) })
        }
    }

    /// Never yields a connection.
    struct Unreached;

    impl crate::transport::Listener for Unreached {
        type Stream = tokio::io::DuplexStream;

        async fn accept(&mut self) -> std::io::Result<(Self::Stream, PeerIdentity)> {
            std::future::pending().await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_run_entry_ends_when_the_supervisor_panics() -> TestResult {
        let root = tempfile::tempdir()?;
        let pid = fs::canonicalize(root.path())?.join("pid");
        let script = format!(
            r#"echo $$ > '{}'
"$0" no_report < /dev/null 2> /dev/null | head -n 1
printf '{{"kind":"guard.judge","id":1,"run":"%s","tool":"Bash","class":"fs.read_path","target_class":"outside","input_digest":"sha256:%064d"}}\n' "$EAWF_RUN" 0
exec sleep 45"#,
            pid.display()
        );
        let fixture = Fixture::with(shell_worker(&script)?, SUBSCRIPTION, |workers| {
            workers.reviewer = Arc::new(Panicking);
        })
        .await?;
        let mut live = fixture.hub.workers.live_runs();
        let run = fixture.run().await?;
        assert_eq!(*live.borrow_and_update(), 1, "the Run is registered");
        // What a cancel that came too late to act waits for.
        let waiting = {
            let live = fixture.hub.workers.live.lock();
            let entry = live.values().next().ok_or("the Run is not live")?;
            super::Sending {
                cancel: true,
                replayed: false,
                status: entry.status.clone(),
            }
        };

        tokio::time::timeout(Duration::from_secs(10), live.wait_for(|count| *count == 0))
            .await
            .map_err(|_| "the panicked Run stays live")??;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(waiting.settled().await.status, RunStatus::Failed);
        assert!(!fixture.run_home(&run).exists(), "the Run home is removed");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors[0]["code"], "supervisor_failed", "{errors:?}");
        let late = fixture
            .control(&run, json!({"control": "interrupt"}), "late")
            .await?;
        assert_eq!(codes(&late), ["illegal_transition"], "{late}");
        let worker = PathBuf::from("/proc").join(fs::read_to_string(&pid)?.trim());
        assert!(!worker.exists(), "the worker outlived its supervisor");
        let queue = fixture.queue().await?;
        assert_eq!(queue["runs"], json!([]), "{queue}");
        let idle_exit = Duration::from_millis(200);
        tokio::time::timeout(
            Duration::from_secs(10),
            crate::server::serve_until_idle(Unreached, Arc::clone(&fixture.hub), idle_exit),
        )
        .await
        .map_err(|_| "the hub does not exit while idle")?;
        Ok(())
    }

    /// What the code under test logs on this thread.
    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Log {
        /// Starts a log, which ends when the returned guard drops.
        pub(crate) fn start() -> (Self, tracing::subscriber::DefaultGuard) {
            let log = Self::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            (log, tracing::subscriber::set_default(subscriber))
        }

        /// The lines logged so far.
        pub(crate) fn text(&self) -> String {
            let bytes = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    /// Runs `work` and returns what it logged besides its output.
    async fn logged<F: Future>(work: F) -> (F::Output, String) {
        let (log, guard) = Log::start();
        let done = work.await;
        drop(guard);
        (done, log.text())
    }

    #[tokio::test]
    async fn a_fallback_that_is_signed_out_is_skipped_with_a_log_line() -> TestResult {
        let codex = fake_codex()?;
        let fixture = Fixture::with(Launcher::Drivers, "schema_version = \"2.0\"\n", |workers| {
            with_codex(workers, &codex).unwrap();
            fs::remove_file(workers.operator_home.join(".codex/auth.json")).unwrap();
        })
        .await?;

        let (answer, log) = logged(fixture.dispatch("dispatch")).await;

        assert_eq!(answer?["driver_fallback"]["driver"], "session");
        let skipped: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("a fall-back is skipped"))
            .collect();
        assert_eq!(skipped.len(), 1, "{log}");
        assert!(
            skipped[0].contains(TASK) && skipped[0].contains("codex"),
            "{log}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_run_paths_follow_seen_home() -> TestResult {
        let root = tempfile::tempdir()?;
        let folders = RunFolders::create(
            &root.path().join("runs"),
            &"ABC".parse()?,
            &"RUN-00000001".parse()?,
        )?;
        let mut confined = Vec::new();
        for confinement in [Confinement::Jail, Confinement::Off] {
            let mut operator = PathBuf::new();
            let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
                workers.confinement = confinement;
                operator.clone_from(&workers.operator_home);
            })
            .await?;
            let (home, tmp) = cli_run_paths(&fixture.hub.workers, &folders);
            confined.push((home == operator, home.to_path_buf(), tmp.to_path_buf()));
        }
        assert!(confined[0].0, "the jail shows the operator's home");
        assert_eq!(confined[0].2, Path::new("/tmp"));
        let run_dir = root.path().join("runs/ABC-RUN-00000001");
        assert_eq!(
            confined[1],
            (false, run_dir.join("home"), run_dir.join("tmp")),
            "with no jail the program uses the Run's own folders"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guard_requests_are_answered_and_each_decision_recorded() -> TestResult {
        let worker = fake_worker()?;
        let root = tempfile::tempdir()?;
        let seen = fs::canonicalize(root.path())?.join("seen.jsonl");
        // The shell puts three guard requests after the fake worker's hello
        // and copies what the hub answers before it reports, so the test
        // reads both sides.
        let script = r#"
judge() {
  printf '{"kind":"guard.judge","id":%s,"run":"%s","tool":"Bash","class":"%s","target_class":"%s","input_digest":"sha256:%s"}\n' \
    "$1" "$EAWF_RUN" "$2" "$3" 0000000000000000000000000000000000000000000000000000000000000000
}
exec 3<&0
"$0" report < /dev/null | {
  IFS= read -r hello
  printf '%s\n' "$hello"
  judge 1 git.write git_local
  judge 2 hub.read_tool hub
  judge 3 fs.read_path outside
  for answer in deny allow review deny; do
    IFS= read -r line <&3
    printf '%s\n' "$line" >> "$1"
  done
  cat
}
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
        let fixture = Fixture::with(launcher, SUBSCRIPTION, |workers| {
            workers.reviewer = Arc::new(Denying::default());
        })
        .await?;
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
                    json!(1),
                    json!("allow"),
                    json!("hub.read_tool"),
                    json!("hub")
                ),
                (
                    json!(2),
                    json!("deny"),
                    json!("fs.read_path"),
                    json!("outside")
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
                (json!(2), json!("allow")),
                (json!(3), json!("review")),
                (json!(3), json!("deny")),
            ],
            "a reviewed request gets review, then the review's decision"
        );
        Ok(())
    }

    /// The tests of a Run whose calls go to a reviewer Run.
    mod reviewed {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::Duration;

        use eawf_hook::rules::{RuleId, Tier};
        use eawf_jail::policy::Profile;
        use eawf_model::keys::RunKey;
        use eawf_model::worker::{GuardJudge, Judgement, RefusalTier};
        use eawf_store::record::Activity as StoreActivity;
        use serde_json::{Value, json};

        use super::{
            Fixture, SUBSCRIPTION, TASK, TestResult, codes, repo_at, scenario, shell_worker,
        };
        use crate::jail::record::{Decisions, REFUSAL_FILE};
        use crate::jail::review::{Reviews, RunReviewer};
        use crate::resolve::repo_for;

        /// The Run that asks, the fixture's first.
        const AUTHOR: &str = "RUN-00000001";

        /// The reviewer Run of the author's first review.
        const REVIEWER: &str = "RUN-00000002";

        /// The end of a reviewer that allows the call for the Run.
        const ALLOWS: &str = r#""$0" report | verdict '{\\"verdict\\":\\"allow\\",\\"scope\\":\\"run\\",\\"reason\\":\\"needed\\"}'"#;

        /// A fixture whose dispatched Run leaves the file `draft` in its
        /// worktree, asks to read each folder of `asks` at once, writes the
        /// answers to the file `seen` beside the main checkout and reports
        /// after two answers to each. Its reviewer Runs run the shell line
        /// `reviewer`, in which `verdict` puts its argument in the place of
        /// the report's summary and `held` waits for the file `go` beside
        /// the main checkout.
        async fn asking(
            asks: &[&str],
            reviewer: &str,
        ) -> Result<Fixture, Box<dyn std::error::Error>> {
            let script = format!(
                r#"
beside="$PWD/../../../.."
verdict() {{ sed "s|\"summary\":\"[^\"]*\"|\"summary\":\"$1\"|g"; }}
held() {{ while [ ! -e "$beside/go" ]; do sleep 0.05; done; }}
if [ "$EAWF_RUN" != {AUTHOR} ]; then {reviewer}
exit; fi
exec 3<&0
echo work > draft
"$0" report < /dev/null | {{
  IFS= read -r hello
  printf '%s\n' "$hello"
  id=0
  for target in {asks}; do
    id=$((id + 1))
    printf '{{"kind":"guard.judge","id":%s,"run":"%s","tool":"Read","class":"fs.read_path","target_class":"%s","input_digest":"sha256:%064d"}}\n' "$id" "$EAWF_RUN" "$target" 0
  done
  for target in {asks} {asks}; do
    IFS= read -r line <&3
    printf '%s\n' "$line" >> "$beside/seen"
  done
  cat
}}"#,
                asks = asks.join(" "),
            );
            Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await
        }

        /// The folder beside the main checkout of a fixture of [`asking`].
        fn beside(fixture: &Fixture) -> Result<PathBuf, Box<dyn std::error::Error>> {
            let folder = fixture.main.parent().ok_or("the checkout has no parent")?;
            Ok(folder.to_path_buf())
        }

        /// The judgements the author of an [`asking`] fixture read, each with
        /// the id of its request.
        fn seen(fixture: &Fixture) -> Result<Vec<(u64, Value)>, Box<dyn std::error::Error>> {
            let Ok(text) = fs::read_to_string(beside(fixture)?.join("seen")) else {
                return Ok(Vec::new());
            };
            text.lines()
                .map(|line| {
                    let line: Value = serde_json::from_str(line)?;
                    let id = line["answer"].as_u64().ok_or("an answer has no id")?;
                    Ok((id, line["reply"]["judgement"].clone()))
                })
                .collect()
        }

        /// The Runs the fixture's records opened, in order.
        fn opened_runs(fixture: &Fixture) -> Result<Vec<String>, Box<dyn std::error::Error>> {
            Ok(fixture
                .records()?
                .iter()
                .filter(|record| record["kind"] == "run.open")
                .filter_map(|record| record["data"]["run"].as_str().map(str::to_owned))
                .collect())
        }

        /// The file the author left in the worktree of the fixture's Task.
        fn draft(fixture: &Fixture) -> Result<String, Box<dyn std::error::Error>> {
            let tree = repo_at(&fixture.main).worktree(&TASK.to_lowercase());
            Ok(fs::read_to_string(tree.join("draft"))?)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_reviewer_starts_one_reviewer_run_and_parses_its_verdict() -> TestResult {
            let fixture = asking(&["outside"], ALLOWS).await?;
            assert_eq!(fixture.run().await?, AUTHOR);

            assert_eq!(fixture.ended(AUTHOR).await?["status"], "COMPLETED");

            assert_eq!(opened_runs(&fixture)?, [AUTHOR, REVIEWER]);
            let open = &fixture.of("run.open", REVIEWER)?[0];
            assert_eq!(open["parent_run"], AUTHOR, "{open}");
            assert_eq!(open["activity"], "review", "{open}");
            let launch = fixture.of("run.launch", REVIEWER)?;
            assert_eq!(launch.len(), 1, "{launch:?}");
            assert_eq!(launch[0]["max_turns"], 2, "{launch:?}");
            assert_eq!(fixture.ended(REVIEWER).await?["status"], "COMPLETED");
            let answers: Vec<Value> = seen(&fixture)?
                .into_iter()
                .map(|(_, judgement)| judgement["decision"].clone())
                .collect();
            assert_eq!(answers, ["review", "allow"]);
            let rows = fixture.of("sandbox_decision", AUTHOR)?;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["decided_by"], format!("reviewer:{REVIEWER}"));
            assert_eq!(rows[0]["decision"], "allow");
            assert_eq!(rows[0]["scope"], "run");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn run_reviewer_fails_closed() -> TestResult {
            // The second report breaks the protocol, so no Run that ends well
            // gave the allow in the first.
            let twice = format!(
                r#"said=$({ALLOWS}); printf '%s\n' "$said"; printf '%s\n' "$said" | tail -n 1"#
            );
            // The last two come to no decision, so they count as no denial.
            let parses = "the reviewer's answer is no JSON object";
            for (reviewer, status, how) in [
                (r#""$0" report"#, "COMPLETED", parses),
                (r#""$0" no_report"#, "FAILED", "ended with no report"),
                (r#""$0" crash"#, "FAILED", "ended with no report"),
                (twice.as_str(), "FAILED", "ended with no report"),
                (r#""$0" rate_limit"#, "FAILED", "did not come to decide"),
                ("exit 1", "FAILED", "did not come to decide"),
            ] {
                let fixture = asking(&["outside"], reviewer).await?;
                fixture.run().await?;

                assert_eq!(fixture.ended(AUTHOR).await?["status"], "COMPLETED");

                assert_eq!(
                    fixture.ended(REVIEWER).await?["status"],
                    status,
                    "{reviewer}"
                );
                let answers = seen(&fixture)?;
                let (_, answer) = &answers[1];
                assert_eq!(answer["decision"], "deny", "{reviewer}: {answer}");
                assert_eq!(answer["refusal"]["tier"], 2, "{reviewer}: {answer}");
                let reason = answer["refusal"]["reason"].as_str().ok_or("no reason")?;
                assert!(
                    reason.starts_with("reviewer_unavailable: ") && reason.ends_with(how),
                    "{reviewer}: {reason}"
                );
            }
            Ok(())
        }

        /// The rule table allows the first call to a worker Run and sends
        /// the last to review.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn reviewer_tools_calls_that_still_come_are_all_refused() -> TestResult {
            let reviewer = format!(
                r#"exec 3<&0
"$0" report < /dev/null | {{
  IFS= read -r hello
  printf '%s\n' "$hello"
  id=0
  for call in Bash:hub.read_tool Edit:fs.outside_writable Bash:fs.read_path; do
    id=$((id + 1))
    printf '{{"kind":"guard.judge","id":%s,"run":"%s","tool":"%s","class":"%s","target_class":"hub","input_digest":"sha256:%064d"}}\n' "$id" "$EAWF_RUN" "${{call%%:*}}" "${{call#*:}}" 0
    IFS= read -r line <&3
  done
  {}
}}"#,
                ALLOWS.replace(r#""$0" report"#, "cat")
            );
            let fixture = asking(&["outside"], &reviewer).await?;
            fixture.run().await?;
            assert_eq!(fixture.ended(AUTHOR).await?["status"], "COMPLETED");
            assert_eq!(fixture.ended(REVIEWER).await?["status"], "COMPLETED");

            let rows = fixture.of("sandbox_decision", REVIEWER)?;
            assert_eq!(rows.len(), 3, "{rows:?}");
            for row in &rows {
                assert_eq!(row["decision"], "deny", "{row}");
                assert_eq!(row["rule_id"], "guard.unjudged", "{row}");
            }
            assert_eq!(opened_runs(&fixture)?, [AUTHOR, REVIEWER]);
            Ok(())
        }

        /// Each of these endings gives the Run of a Task a salvage turn, a
        /// retry or a commit.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_ended_reviewer_run_leaves_the_worktree_and_starts_nothing() -> TestResult {
            for reviewer in [
                r#""$0" crash"#,
                r#""$0" error_max_turns"#,
                r#""$0" report | sed 's|"changed_paths":\[[^]]*\]|"changed_paths":["draft"]|g'"#,
            ] {
                let fixture = asking(&["outside"], reviewer).await?;
                fixture.run().await?;

                fixture.ended(AUTHOR).await?;
                fixture.ended(REVIEWER).await?;

                fixture
                    .hub
                    .workers
                    .live_runs()
                    .wait_for(|live| *live == 0)
                    .await?;
                assert_eq!(opened_runs(&fixture)?, [AUTHOR, REVIEWER], "{reviewer}");
                assert_eq!(fixture.of("run.launch", REVIEWER)?.len(), 1, "{reviewer}");
                let errors = fixture.of("run.error", REVIEWER)?;
                assert!(
                    errors
                        .iter()
                        .all(|error| error["code"] != "commit_unbatched"),
                    "{reviewer}: {errors:?}"
                );
                assert_eq!(draft(&fixture)?, "work\n", "{reviewer}");
            }
            Ok(())
        }

        /// The first answer to a request stops the worker's own time limit
        /// for it, so none waits for the review before it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_review_under_way_holds_up_no_other_request() -> TestResult {
            let fixture = asking(&["one", "two"], &format!("held; {ALLOWS}")).await?;
            fixture.run().await?;
            fixture.wait_for("run.phase", REVIEWER, |_| true).await?;
            tokio::time::timeout(Duration::from_secs(20), async {
                while seen(&fixture)?.len() < 2 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok::<(), Box<dyn std::error::Error>>(())
            })
            .await
            .map_err(|_| "the second request waits for the first review")??;
            let first: Vec<(u64, Value)> = seen(&fixture)?
                .into_iter()
                .map(|(id, judgement)| (id, judgement["decision"].clone()))
                .collect();
            assert_eq!(first, [(1, json!("review")), (2, json!("review"))]);

            fs::write(beside(&fixture)?.join("go"), "")?;
            assert_eq!(fixture.ended(AUTHOR).await?["status"], "COMPLETED");
            assert_eq!(opened_runs(&fixture)?.len(), 3);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_author_ends_its_reviewer_run_first() -> TestResult {
            // The reviewer heeds no cancel, so it lives until the hub kills it.
            let stubborn = r#""$0" no_report < /dev/null 2> /dev/null | head -n 1; exec sleep 600"#;
            let fixture = asking(&["outside"], stubborn).await?;
            fixture.run().await?;
            fixture.wait_for("run.phase", REVIEWER, |_| true).await?;

            // The reviewer changes nothing about the Task's one Run.
            let refused = fixture.dispatch("second").await?;
            assert_eq!(codes(&refused), ["child_scope_active"], "{refused}");
            assert_eq!(refused["errors"][0]["entity_ref"], AUTHOR, "{refused}");

            fixture
                .control(AUTHOR, json!({"control": "cancel"}), "cancel")
                .await?;

            assert_eq!(fixture.ended(AUTHOR).await?["status"], "CANCELLED");
            let ends: Vec<String> = fixture
                .records()?
                .iter()
                .filter(|record| {
                    record["kind"] == "run.status" && record["data"]["status"] == "CANCELLED"
                })
                .filter_map(|record| record["data"]["run"].as_str().map(str::to_owned))
                .collect();
            assert_eq!(ends, [REVIEWER, AUTHOR]);
            assert_eq!(draft(&fixture)?, "work\n");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_reviewer_run_without_a_verdict_in_time_fails_and_ends() -> TestResult {
            // Both Runs only wait, so the review asked here is the only one.
            let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
            fixture.run().await?;
            fixture
                .wait_for("run.phase", AUTHOR, |phase| phase["phase"] == "spawned")
                .await?;
            let state = repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let run: RunKey = AUTHOR.parse()?;
            let digest = format!("sha256:{}", "1".repeat(64)).try_into()?;
            let decisions = Decisions::new(
                run.clone(),
                StoreActivity::Research,
                digest,
                Arc::clone(&state),
                fixture.main.join(REFUSAL_FILE),
            );
            let reviews = Reviews::new(
                Arc::clone(&fixture.hub),
                state,
                (run.clone(), TASK.parse()?),
                Profile::Standard,
                Some(Arc::new(RunReviewer)),
            );
            let request = GuardJudge {
                id: 1,
                run,
                tool: "Read".to_owned(),
                class: "fs.read_path".to_owned(),
                target_class: "outside".to_owned(),
                input_digest: format!("sha256:{}", "0".repeat(64)).try_into()?,
            };
            let rule = RuleId::parse("fs.read_path").ok_or("no such rule")?;
            let until = tokio::time::Instant::now() + Duration::from_secs(3);

            let answered = reviews
                .request(&decisions, &request, (rule, Tier::Reviewer), until)
                .await;

            let Judgement::Deny { refusal } = answered.judgement else {
                return Err("a review without a verdict let the call run".into());
            };
            assert_eq!(refusal.tier, RefusalTier::Reviewer);
            assert_eq!(
                refusal.reason,
                "reviewer_unavailable: no verdict within 300 s"
            );
            assert_eq!(fixture.ended(REVIEWER).await?["status"], "CANCELLED");
            Ok(())
        }
    }

    /// A reviewer that denies every call, each as a reviewer Run of its own.
    #[derive(Debug, Default)]
    struct Denying(std::sync::atomic::AtomicU32);

    impl crate::jail::review::Reviewer for Denying {
        fn review<'a>(
            &'a self,
            _hub: &'a Arc<Hub>,
            _state: &'a Arc<crate::repo_state::RepoState>,
            _run: crate::jail::review::ReviewerRun,
        ) -> crate::jail::review::Reviewing<'a> {
            use crate::jail::review::{Decision, ReviewFailed, Reviewed, Scope, Verdict};

            let number = 901 + self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                Ok(Reviewed {
                    run: format!("RUN-{number:08}")
                        .parse()
                        .map_err(|error| ReviewFailed {
                            reason: format!("{error}"),
                            ran: true,
                        })?,
                    verdict: Verdict {
                        verdict: Decision::Deny,
                        scope: Scope::Once,
                        reason: "the goal needs no such call".to_owned(),
                    },
                })
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reviewer_denial_limit_stops_the_run() -> TestResult {
        let root = tempfile::tempdir()?;
        let pid = fs::canonicalize(root.path())?.join("pid");
        // The worker would go on for ten minutes after its third request.
        let script = format!(
            r#"echo $$ > '{}'
"$0" no_report < /dev/null 2> /dev/null | head -n 1
for id in 1 2 3; do
  printf '{{"kind":"guard.judge","id":%s,"run":"%s","tool":"Read","class":"fs.read_path","target_class":"folder_%s","input_digest":"sha256:%064d"}}\n' "$id" "$EAWF_RUN" "$id" 0
done
exec sleep 600"#,
            pid.display()
        );
        let fixture = Fixture::with(shell_worker(&script)?, SUBSCRIPTION, |workers| {
            workers.reviewer = Arc::new(Denying::default());
        })
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        assert_eq!(ended["exit_class"], "cancelled", "{ended}");
        let worker = PathBuf::from("/proc").join(fs::read_to_string(&pid)?.trim());
        assert!(!worker.exists(), "the worker outlived the denial limit");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "reviewer_denial_limit", "{errors:?}");
        let deciders: Vec<Value> = fixture
            .of("sandbox_decision", &run)?
            .iter()
            .map(|row| row["decided_by"].clone())
            .collect();
        assert_eq!(
            deciders,
            [
                "reviewer:RUN-00000901",
                "reviewer:RUN-00000902",
                "reviewer:RUN-00000903"
            ]
        );
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let waiting = state.read(|index| {
            index
                .question_sets()
                .values()
                .flat_map(|opened| &opened.questions)
                .filter(|question| question.status == eawf_model::question::QuestionStatus::Waiting)
                .count()
        });
        assert_eq!(waiting, 1, "one operator question is open");
        Ok(())
    }

    /// A user layer under which each registry host goes to review.
    fn strict() -> String {
        format!("{SUBSCRIPTION}[jail]\nprofile = \"strict\"\n")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denial_limit_reached_through_the_proxy_stops_a_silent_worker() -> TestResult {
        let fixture = Fixture::with(scenario("sleep")?, &strict(), |workers| {
            workers.reviewer = Arc::new(Denying::default());
        })
        .await?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
            .await?;

        let socket = super::proxy_socket(&fixture.run_home(&run), super::PROXY_SOCKET);
        for _ in 0..3 {
            let answer = connect_reply(socket.clone(), "index.crates.io").await?;
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        }

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "reviewer_denial_limit", "{errors:?}");
        let rows = fixture.of("sandbox_decision", &run)?;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().all(|row| row["tier"] == 2), "{rows:?}");
        let questions = fixture
            .records()?
            .iter()
            .filter(|record| record["kind"] == "question.set")
            .count();
        assert_eq!(questions, 1, "one operator question is open");
        Ok(())
    }

    /// A worker bundle that writes its Run contract to `<Run>.json` in the
    /// contract's `cwd`. The first Run then waits for its input to close; a
    /// reviewer Run gives no verdict.
    const CONTRACT_ENTRY: &str = r#"import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const run = process.env.EAWF_RUN;
let first = true;
for await (const line of createInterface({ input: process.stdin })) {
  if (first) {
    first = false;
    writeFileSync(join(JSON.parse(line).cwd, `${run}.json`), line);
    if (run !== "RUN-00000001") {
      process.exit(1);
    }
  }
}
process.exit(1);
"#;

    /// Has the first Run of `fixture` reach a host only a reviewer Run can
    /// allow, once the file `started` says its worker runs, and ends both.
    async fn reviewed_connection(fixture: &Fixture, started: &Path) -> TestResult {
        let run = fixture.run().await?;
        assert_eq!(run, "RUN-00000001");
        tokio::time::timeout(RECORD_WAIT, async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        let socket = super::proxy_socket(&fixture.run_home(&run), super::PROXY_SOCKET);
        let answer = connect_reply(socket, "index.crates.io").await?;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        let launch = fixture.of("run.launch", "RUN-00000002")?;
        assert_eq!(launch[0]["max_turns"], 2, "{launch:?}");
        fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        fixture.ended(&run).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reviewer_tools_of_an_sdk_reviewer_run_only_read_and_its_turns_are_limited()
    -> TestResult {
        let fake = crate::worker::claude_sdk::tests::FakeInstall::new(true)?;
        fs::write(fake.bundle().join("worker-claude.mjs"), CONTRACT_ENTRY)?;
        let install = fake.install.clone();
        let fixture = Fixture::with(Launcher::Drivers, &strict(), |workers| {
            workers.claude_sdk = install;
            workers.env.insert("PATH".into(), "/usr/bin".into());
        })
        .await?;
        let tree = repo_at(&fixture.main).worktree(&TASK.to_lowercase());
        let contract = |run: &str| tree.join(format!("{run}.json"));

        reviewed_connection(&fixture, &contract("RUN-00000001")).await?;

        for (run, tools, turns) in [
            ("RUN-00000001", Value::Null, Value::Null),
            ("RUN-00000002", json!(["Glob", "Grep", "Read"]), json!(2)),
        ] {
            let seen: Value = serde_json::from_slice(&fs::read(contract(run))?)?;
            assert_eq!(seen["tools"], tools, "{run}");
            assert_eq!(seen["max_turns"], turns, "{run}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reviewer_tools_of_a_claude_p_reviewer_run_only_read_and_its_turns_are_limited()
    -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        let bin = fs::canonicalize(root.path())?;
        let claude = bin.join("claude");
        fs::write(
            &claude,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = auth ]; then echo '{{\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n\
                 printf '%s\\n' \"$@\" > '{bin}'/\"$EAWF_RUN\"\n\
                 [ \"$EAWF_RUN\" = RUN-00000001 ] || exit 1\n\
                 while read -r line; do :; done\n",
                bin = bin.display()
            ),
        )?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        let layer = format!("{}[providers.claude]\ndriver = \"cli\"\n", strict());
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| {
            workers.env.insert("PATH".into(), bin.clone().into());
        })
        .await?;

        reviewed_connection(&fixture, &bin.join("RUN-00000001")).await?;

        for (run, tools, turns) in [
            (
                "RUN-00000001",
                "Bash,Edit,Glob,Grep,NotebookEdit,Read,Task,ToolSearch,WebSearch,Write",
                None,
            ),
            ("RUN-00000002", "Glob,Grep,Read", Some("2")),
        ] {
            let text = fs::read_to_string(bin.join(run))?;
            let after = |flag: &str| text.lines().skip_while(|arg| *arg != flag).nth(1);
            assert_eq!(after("--tools"), Some(tools), "{run}");
            assert_eq!(after("--max-turns"), turns, "{run}");
        }
        Ok(())
    }

    /// A worker bundle that keeps a transcript of each session in its home
    /// and refuses to start one whose transcript is there, as Claude Code
    /// does. Its fresh turn ends as `ENDING` says, any later one reports from
    /// the session `LATER`.
    const SESSION_ENTRY: &str = r#"import { appendFileSync, existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const write = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const { cwd, prompt, resume_prompt, session_id, turn } = JSON.parse((await lines.next()).value);
appendFileSync(join(cwd, "openings.jsonl"), `${JSON.stringify([turn, prompt, resume_prompt])}\n`);
const transcript = join(process.env.HOME, `${session_id}.jsonl`);
if (existsSync(transcript) === (turn === "fresh")) {
  console.error(`Session ID ${session_id} is ${turn === "fresh" ? "already in use" : "not there"}`);
  process.exit(1);
}
writeFileSync(transcript, "");
write({
  kind: "hello", protocol: "1.0", auth_source: "subscription", cache_ttl: "5m", model_applied: "m",
  effort_applied: "high", cli_version: "2.1.354", sdk_version: "0.3.354",
});
const event = (payload) => write({ kind: "event", payload });
const spent = (inputTokens) => ({ model_usage_since_last_result: { m: { inputTokens, outputTokens: 1 } } });
if (turn === "fresh") {
  event({ type: "system", subtype: "init", session_id });
  ENDING;
  process.exitCode = 1;
} else {
  event({ type: "system", subtype: "init", session_id: LATER });
  // A line of the hub before the result would be a steer it no longer sends.
  if (await Promise.race([lines.next(), new Promise((resolve) => setTimeout(resolve, 200))])) process.exit(3);
  event({ type: "result", subtype: "success", is_error: false, session_id: LATER, ...spent(30) });
  const report = {
    verdict: "blocked", criteria: [], changed_paths: [], artifacts: [], followups: [], summary: turn,
  };
  write({ kind: "report", report });
}
process.stdin.destroy();
"#;

    /// An install whose bundle is [`SESSION_ENTRY`] with `ending` and `later`.
    fn sessions_install(
        ending: &str,
        later: &str,
    ) -> Result<crate::worker::claude_sdk::tests::FakeInstall, Box<dyn Error>> {
        let fake = crate::worker::claude_sdk::tests::FakeInstall::new(true)?;
        let entry = SESSION_ENTRY
            .replace("ENDING", ending)
            .replace("LATER", later);
        fs::write(fake.bundle().join("worker-claude.mjs"), entry)?;
        Ok(fake)
    }

    /// A repository whose Claude workers run [`SESSION_ENTRY`] with `ending`
    /// and `later`, beside the install that holds it.
    async fn on_sessions(
        ending: &str,
        later: &str,
    ) -> Result<(Fixture, crate::worker::claude_sdk::tests::FakeInstall), Box<dyn Error>> {
        let fake = sessions_install(ending, later)?;
        let install = fake.install.clone();
        let fixture = Fixture::with(Launcher::Drivers, SUBSCRIPTION, |workers| {
            workers.claude_sdk = install;
            workers.env.insert("PATH".into(), "/usr/bin".into());
        })
        .await?;
        Ok((fixture, fake))
    }

    /// The turn cap ending of an SDK worker's session.
    const AT_THE_CAP: &str = r#"event({ type: "result", subtype: "error_max_turns", is_error: true, session_id, ...spent(500) })"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_limit_of_an_sdk_run_is_followed_by_a_salvage_turn_in_the_same_session()
    -> TestResult {
        let (fixture, _install) = on_sessions(AT_THE_CAP, "session_id").await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;

        let errors = fixture.of("run.error", &run)?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}: {errors:?}");
        assert_eq!(ended["exit_class"], "turn_cap", "{ended}");
        assert_eq!(ended["salvaged"], true, "{ended}");
        let turns: Vec<Value> = fixture
            .of("run.launch", &run)?
            .iter()
            .map(|launch| launch["max_turns"].clone())
            .collect();
        assert_eq!(turns, [Value::Null, json!(2)]);
        assert_eq!(fixture.of("run.session", &run)?.len(), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_of_a_salvaged_run_adds_up_every_result_of_both_workers() -> TestResult {
        // The first worker gives two results, as after a steer.
        let steered = format!("{AT_THE_CAP}; {AT_THE_CAP}");
        let (fixture, _install) = on_sessions(&steered, "session_id").await?;
        let run = fixture.run().await?;
        assert_eq!(fixture.ended(&run).await?["salvaged"], true);

        let total = fixture
            .call("runtime.run.usage.read", json!({"run": run}))
            .await?;

        assert_eq!(total["input_tokens"], 1030, "{total}");
        assert_eq!(total["output_tokens"], 3, "{total}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_sdk_retry_resumes_the_session_of_the_crashed_run() -> TestResult {
        let (fixture, _install) = on_sessions("", "session_id").await?;
        let run = fixture.run().await?;

        let retried = fixture.ended(RETRY).await?;

        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");
        let errors = fixture.of("run.error", RETRY)?;
        assert_eq!(retried["status"], "COMPLETED", "{retried}: {errors:?}");
        let session = |run: &str| -> Result<Value, Box<dyn Error>> {
            Ok(fixture.of("run.session", run)?[0]["provider_session"].clone())
        };
        assert_eq!(session(RETRY)?, session(&run)?);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_opened_in_place_of_the_resumed_one_is_recorded() -> TestResult {
        let (fixture, _install) = on_sessions(AT_THE_CAP, r#""another""#).await?;
        let run = fixture.run().await?;
        fixture.ended(&run).await?;

        let sessions = fixture.of("run.session", &run)?;

        assert_eq!(sessions.len(), 2, "{sessions:?}");
        assert_eq!(sessions[1]["provider_session"], "another");
        Ok(())
    }

    /// The fixture with the user layer `layer` and `change` made to its
    /// workers, once its hub restarted while RUN-00000001 of [`TASK`] ran in
    /// the provider session `session`.
    pub(crate) async fn restarted(
        layer: &str,
        session: &str,
        change: impl FnOnce(&mut Workers),
    ) -> Result<Fixture, Box<dyn Error>> {
        // Recovery stops the scopes of its instance, which every test
        // process of the user shares, so this hub has one of its own.
        let instance = Instance::parse(&format!("t{}-again", std::process::id()))?;
        let fixture = Fixture::with(Launcher::Drivers, layer, |workers| {
            workers.instance = instance;
            change(workers);
        })
        .await?;
        let run: RunKey = "RUN-00000001".parse()?;
        let left = [
            Body::EntityCreated(EntityCreated {
                request: RequestStamp::new("runtime.task.dispatch", "first", &json!({}))?,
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
            Body::RunOpen(Box::new(RunOpen {
                run: run.clone(),
                kind: RunKind::Worker,
                provider: eawf_store::record::Provider::Claude,
                harness: None,
                session_ref: session.to_owned(),
                task_key: Some(TASK.parse()?),
                job_key: None,
                parent_run: None,
                retry_of: None,
                activity: eawf_store::record::Activity::Implement,
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })),
            Body::RunStatus(RunStatusSet::moved(run.clone(), RunStatus::Running, None)),
            Body::RunSession(RunSession {
                run,
                provider_session: session.to_owned(),
            }),
        ];
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        for body in left {
            let actor = "hub".to_owned();
            state.submit(NewRecord { actor, body })?.await?;
        }
        drop(state);
        let closed = fixture.hub.repos.close(&PROJECT.parse()?).await;
        drop(closed.map_err(|error| error.to_string())?);

        crate::recovery::at_boot(&fixture.hub).await;
        Ok(fixture)
    }

    /// The messages each worker of [`SESSION_ENTRY`] got to open its session
    /// with, in the order they started: the turn, the prompt of a session
    /// that starts and the one of a session that goes on.
    fn openings(fixture: &Fixture) -> Result<Vec<Value>, Box<dyn Error>> {
        let tree = repo_at(&fixture.main).worktree(&TASK.to_lowercase());
        Ok(fs::read_to_string(tree.join("openings.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_of_an_sdk_salvage_turn_is_the_report_now_message_and_no_steer_follows()
    -> TestResult {
        let (fixture, _install) = on_sessions(AT_THE_CAP, "session_id").await?;
        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["salvaged"], true);

        assert_eq!(
            openings(&fixture)?,
            [
                json!(["fresh", packet(&[])?, null]),
                json!([
                    "salvage",
                    packet(&[])?,
                    crate::worker::exit::SALVAGE_MESSAGE
                ]),
            ]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_of_an_sdk_retry_is_the_resume_message_and_no_new_packet() -> TestResult {
        let (fixture, _install) = on_sessions("", "session_id").await?;
        fixture.run().await?;

        assert_eq!(fixture.ended(RETRY).await?["status"], "COMPLETED");

        let message = "the previous attempt ended by crash; continue where it stopped";
        assert_eq!(
            openings(&fixture)?,
            [
                json!(["fresh", packet(&[])?, null]),
                json!(["resumed", packet(&[])?, message]),
            ]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_of_an_sdk_run_after_a_hub_restart_is_the_resume_message_beside_the_packet()
    -> TestResult {
        let fake = sessions_install("", "session_id")?;
        let install = fake.install.clone();
        // The fake refuses to go on with a session its home does not hold,
        // so the Run is retried in a new one, which crashes too. The packet
        // of the retry names the file the first worker left.
        let fixture = restarted(SUBSCRIPTION, "gone", |workers| {
            workers.claude_sdk = install;
            workers.env.insert("PATH".into(), "/usr/bin".into());
        })
        .await?;

        fixture.ended(RETRY).await?;

        assert_eq!(
            openings(&fixture)?,
            [
                json!(["resumed", packet(&[])?, crate::recovery::RESUME_STEER]),
                json!(["fresh", packet(&["openings.jsonl"])?, null]),
            ]
        );
        Ok(())
    }

    /// Codex goes on with no thread: a retry begins a new one, which gets
    /// the packet with the files the failed Run left, then the steer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_of_a_codex_retry_is_the_packet_then_the_steer() -> TestResult {
        let folder = tempfile::tempdir()?;
        let transcript = folder.path().join("transcript.jsonl");
        fs::write(&transcript, codex_replies(1, false))?;
        // The app-server of the first launch ends during its turn.
        let script = r#"
f="$1"; log="$2/$EAWF_RUN"
emit() { sed -n "$1p" "$f"; }
hear() { IFS= read -r l && printf '%s
' "$l" >> "$log"; }
hear; emit 1,2
hear
hear; emit 3,3
hear; emit 4,5
hear; emit '6,$'
[ "$EAWF_RUN" = RUN-00000001 ] && { : > left.txt; exit 1; }
hear
while read -r l; do :; done
"#;
        let launcher = Launcher::Program(WorkerProgram {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                transcript.into_os_string(),
                folder.path().into(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let fixture = Fixture::with(launcher, ON_CODEX, |workers| {
            with_codex(workers, &folder).unwrap();
        })
        .await?;
        let run = fixture.run().await?;
        assert_eq!(fixture.ended(&run).await?["exit_class"], "crash");

        let steer = "the previous attempt ended by crash; continue where it stopped";
        let log = folder.path().join(RETRY);
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        let heard = loop {
            let heard = fs::read_to_string(&log).unwrap_or_default();
            if heard.contains(steer) {
                break heard;
            }
            assert!(tokio::time::Instant::now() < deadline, "no steer: {heard}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let packet = json!(packet(&["left.txt"])?).to_string();
        assert!(
            heard.find(&packet).ok_or("no packet")? < heard.find(steer).ok_or("no steer")?,
            "{heard}"
        );
        fixture
            .control(RETRY, json!({"control": "cancel"}), "cancel")
            .await?;
        Ok(())
    }

    /// The recorded Codex turn up to its start, then `replies` model replies
    /// that each run a command, then, when `answers`, one with the report.
    fn codex_replies(replies: i64, answers: bool) -> String {
        let recorded: Vec<Value> = include_str!("../../tests/fixtures/codex/turn-report.jsonl")
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let of = |method: &str| -> Vec<&Value> {
            recorded
                .iter()
                .filter(|line| line["method"] == method)
                .collect()
        };
        let (items, usage) = (of("item/completed"), of("thread/tokenUsage/updated")[0]);
        let started = recorded
            .iter()
            .position(|line| line["method"] == "turn/started")
            .unwrap_or_default();
        let mut lines = recorded[..=started].to_vec();
        let mut reply = |n: i64, item: Value| {
            lines.push(item);
            let mut usage = usage.clone();
            usage["params"]["tokenUsage"]["total"]["outputTokens"] = json!(n);
            usage["params"]["tokenUsage"]["total"]["reasoningOutputTokens"] = json!(0);
            usage["params"]["tokenUsage"]["total"]["totalTokens"] = json!(1000 * n);
            lines.push(usage);
        };
        for n in 1..=replies {
            let mut ran = items[0].clone();
            ran["params"]["item"] = json!({"type": "commandExecution", "id": format!("run-{n}")});
            reply(n, ran);
        }
        if answers {
            reply(replies + 1, items[2].clone());
            lines.push(of("turn/completed")[0].clone());
        }
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turn_limit_stops_a_codex_run_after_its_last_turn_and_ends_it_at_the_cap() -> TestResult
    {
        use crate::worker::codex::session::tests::FAKE_APP_SERVER;

        for (limit, replies, answers, ending) in [
            // One reply past the limit is never read.
            (", max_turns = 3", 4, true, (Some("turn_cap"), 3)),
            (", max_turns = 3", 3, false, (Some("turn_cap"), 3)),
            // The last allowed turn gives the report.
            (", max_turns = 3", 2, true, (None, 3)),
            ("", 5, true, (None, 6)),
        ] {
            let folder = tempfile::tempdir()?;
            let transcript = folder.path().join("transcript.jsonl");
            fs::write(&transcript, codex_replies(replies, answers))?;
            let launcher = Launcher::Program(WorkerProgram {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!("echo launch >> launches\n{FAKE_APP_SERVER}").into(),
                    "sh".into(),
                    transcript.into_os_string(),
                ],
                folders: Vec::new(),
                contract: None,
            });
            let layer = ON_CODEX.replace("\"high\"", &format!("\"high\"{limit}"));
            let fixture = Fixture::with(launcher, &layer, |workers| {
                with_codex(workers, &folder).unwrap();
            })
            .await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;

            let (class, turns) = ending;
            let status = if class.is_some() {
                "FAILED"
            } else {
                "COMPLETED"
            };
            assert_eq!(ended["status"], status, "{limit} {replies}: {ended}");
            assert_eq!(ended["exit_class"], json!(class), "{limit} {replies}");
            let usage = fixture.of("usage", &run)?;
            assert_eq!(usage.len(), turns, "{limit} {replies}: {usage:?}");
            assert_eq!(usage[turns - 1]["output_tokens"], json!(turns));
            let capped = fixture
                .of("run.error", &run)?
                .iter()
                .any(|error| error["code"] == "turn_cap_reached");
            assert_eq!(capped, class.is_some(), "{limit} {replies}");
            // Its work stays, and no second worker begins the Task again.
            assert_eq!(fixture.of("run.launch", &run)?.len(), 1);
            let tree = repo_at(&fixture.main).worktree(&TASK.to_lowercase());
            assert_eq!(fs::read_to_string(tree.join("launches"))?, "launch\n");
        }
        Ok(())
    }

    /// The question sets `fixture` holds records of.
    fn question_sets(fixture: &Fixture) -> Result<usize, Box<dyn Error>> {
        Ok(fixture
            .records()?
            .iter()
            .filter(|record| record["kind"] == "question.set")
            .count())
    }

    /// A Run one denial short of its limit whose third denial waits for the
    /// repository's guard, which its question needs.
    struct AtTheLimit {
        fixture: Fixture,
        run: String,
        /// The worker ends once this file exists.
        go: PathBuf,
        _marks: TempDir,
        socket: PathBuf,
    }

    impl AtTheLimit {
        /// Dispatches the Run and has its first two hosts denied.
        async fn new() -> Result<Self, Box<dyn Error>> {
            let marks = tempfile::tempdir()?;
            let go = marks.path().join("go");
            let script = format!(
                r#""$0" no_report < /dev/null 2> /dev/null | head -n 1
while [ ! -e '{}' ]; do sleep 0.02; done"#,
                go.display()
            );
            let fixture = Fixture::with(shell_worker(&script)?, &strict(), |workers| {
                workers.reviewer = Arc::new(Denying::default());
            })
            .await?;
            let run = fixture.run().await?;
            fixture
                .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
                .await?;
            let socket = super::proxy_socket(&fixture.run_home(&run), super::PROXY_SOCKET);
            let this = Self {
                fixture,
                run,
                go,
                _marks: marks,
                socket,
            };
            for host in ["index.crates.io", "static.crates.io"] {
                this.denied(host).await?;
            }
            Ok(this)
        }

        /// Asks for `host`, which the proxy refuses.
        async fn denied(&self, host: &str) -> TestResult {
            let answer = connect_reply(self.socket.clone(), host).await?;
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
            Ok(())
        }

        /// Holds the guard while the third denial comes and `meanwhile` runs.
        async fn while_held(&self, meanwhile: impl AsyncFnOnce() -> TestResult) -> TestResult {
            let state = crate::resolve::repo_for(&self.fixture.hub, &self.fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let held = state.mutating().await;
            let third = self.denied("crates.io");
            let window = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(question_sets(&self.fixture)?, 0, "the question waits");
                meanwhile().await?;
                tokio::time::sleep(Duration::from_millis(600)).await;
                drop(held);
                Ok::<(), Box<dyn Error>>(())
            };
            let (third, window) = tokio::join!(third, window);
            window?;
            third
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_past_the_denial_limit_does_not_stop_the_run_before_its_question()
    -> TestResult {
        let at = AtTheLimit::new().await?;

        at.while_held(async || at.denied("registry.npmjs.org").await)
            .await?;

        let ended = at.fixture.ended(&at.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        let errors = at.fixture.of("run.error", &at.run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "reviewer_denial_limit", "{errors:?}");
        assert_eq!(question_sets(&at.fixture)?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_ends_while_its_limit_question_opens_leaves_the_question() -> TestResult {
        for (cancelled, status) in [(true, "CANCELLED"), (false, "FAILED")] {
            let at = AtTheLimit::new().await?;

            at.while_held(async || {
                if cancelled {
                    drop(cancelling(&at.fixture, &at.run)?);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                fs::write(&at.go, "")?;
                Ok(())
            })
            .await?;

            let ended = at.fixture.ended(&at.run).await?;
            assert_eq!(ended["status"], status, "{ended}");
            assert_eq!(question_sets(&at.fixture)?, 1, "{status}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_at_its_denial_limit_in_a_drain_has_its_question_and_the_drain_ends() -> TestResult
    {
        let at = AtTheLimit::new().await?;
        let hub = Arc::clone(&at.fixture.hub);
        let draining = tokio::spawn(async move { hub.repos.drain().await });
        at.fixture.hub.repos.draining().await;

        at.denied("crates.io").await?;

        tokio::time::timeout(Duration::from_secs(30), draining).await??;
        let ended = at.fixture.ended(&at.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        let errors = at.fixture.of("run.error", &at.run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "reviewer_denial_limit", "{errors:?}");
        assert_eq!(question_sets(&at.fixture)?, 1);
        Ok(())
    }

    /// A reviewer that gives no verdict. The end of its review takes a while
    /// and leaves a folder in the place of the run log's file, so the refusal
    /// that answers the request cannot be recorded.
    #[derive(Debug, Default)]
    struct Spoiling {
        /// The run log's folder, once the test knows it.
        log: std::sync::OnceLock<PathBuf>,
        asked: std::sync::atomic::AtomicUsize,
    }

    /// The file the log is kept as while [`Spoiling`] has it away, beside its
    /// folder, and the file itself.
    fn spoiled(log: &Path) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
        for entry in fs::read_dir(log)? {
            let file = entry?.path();
            let name = file
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default();
            if name.starts_with("run-") {
                return Ok((log.with_file_name("kept"), file));
            }
        }
        Err("no run log".into())
    }

    struct Spoil<'a>(&'a Spoiling);

    impl Drop for Spoil<'_> {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(500));
            // Were the log not away, the refusal would have its row and the
            // Run would end COMPLETED.
            if let Some(log) = self.0.log.get()
                && let Ok((kept, file)) = spoiled(log)
            {
                let _ = fs::rename(&file, kept).and_then(|()| fs::create_dir(file));
            }
        }
    }

    impl crate::jail::review::Reviewer for Spoiling {
        fn review<'a>(
            &'a self,
            _hub: &'a Arc<Hub>,
            _state: &'a Arc<crate::repo_state::RepoState>,
            _run: crate::jail::review::ReviewerRun,
        ) -> crate::jail::review::Reviewing<'a> {
            self.asked.fetch_add(1, super::Ordering::SeqCst);
            let spoil = Spoil(self);
            Box::pin(async move {
                let _spoil = spoil;
                std::future::pending().await
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_report_seals_before_the_refusal_of_an_ended_review_is_recorded() -> TestResult {
        let marks = tempfile::tempdir()?;
        let go = marks.path().join("go");
        let script = format!(
            r#""$0" report < /dev/null > '{0}/lines'
head -n 1 '{0}/lines'
while [ ! -e '{1}' ]; do sleep 0.02; done
tail -n +2 '{0}/lines'"#,
            marks.path().display(),
            go.display()
        );
        let reviewer = Arc::new(Spoiling::default());
        let asked = Arc::clone(&reviewer);
        let fixture = Fixture::with(shell_worker(&script)?, &strict(), move |workers| {
            workers.reviewer = asked;
        })
        .await?;
        let log = repo_at(&fixture.main).runtime_path(RuntimeKind::Log);
        reviewer.log.get_or_init(|| log.clone());
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
            .await?;
        let socket = super::proxy_socket(&fixture.run_home(&run), super::PROXY_SOCKET);
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        // No ending is written while the log is away.
        let held = state.mutating().await;
        let kept = log.with_file_name("kept");

        let reported = async {
            while reviewer.asked.load(super::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            fs::write(&go, "")?;
            Ok::<(), Box<dyn Error>>(())
        };
        let (answer, reported) = tokio::join!(connect_reply(socket, "crates.io"), reported);
        reported?;
        let answer = answer?;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        let (_, away) = spoiled(&log)?;
        fs::remove_dir(&away)?;
        fs::rename(&kept, &away)?;
        drop(held);

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "no_report", "{ended}");
        assert!(fixture.of("sandbox_decision", &run)?.is_empty());
        Ok(())
    }

    /// Gives its one verdict once the test lets it.
    #[derive(Debug)]
    struct Slow(tokio::sync::Semaphore, std::sync::atomic::AtomicUsize);

    impl crate::jail::review::Reviewer for Slow {
        fn review<'a>(
            &'a self,
            _hub: &'a Arc<Hub>,
            _state: &'a Arc<crate::repo_state::RepoState>,
            _run: crate::jail::review::ReviewerRun,
        ) -> crate::jail::review::Reviewing<'a> {
            self.1.fetch_add(1, super::Ordering::SeqCst);
            Box::pin(async {
                let _go = self.0.acquire().await;
                Err(crate::jail::review::ReviewFailed {
                    reason: "the test ended the review".to_owned(),
                    ran: false,
                })
            })
        }
    }

    /// A silent worker under a stall time of 60 s, whose connections go to
    /// `reviewer`, on a stopped clock.
    struct Silent {
        run: Stopped,
        socket: PathBuf,
    }

    impl Silent {
        /// Dispatches the Run with `script` under the user layer `layer` and
        /// waits for its hello.
        async fn new(
            script: &str,
            layer: &str,
            reviewer: Arc<dyn crate::jail::review::Reviewer>,
        ) -> Result<Self, Box<dyn Error>> {
            let run = Stopped::with(script, layer, move |workers| {
                workers.reviewer = reviewer;
            })
            .await?;
            run.recorded("run.phase", |data| data["phase"] == "hello")
                .await;
            run.settled().await?;
            let socket = super::proxy_socket(&run.fixture.run_home(&run.run), super::PROXY_SOCKET);
            Ok(Self { run, socket })
        }

        /// Asks for a host of the reviewer's on a thread that ends with the
        /// answer.
        fn asks(&self) -> std::thread::JoinHandle<std::io::Result<String>> {
            let socket = self.socket.clone();
            std::thread::spawn(move || {
                use std::io::{Read as _, Write as _};
                let mut answer = String::new();
                let mut client = std::os::unix::net::UnixStream::connect(socket)?;
                client.write_all(b"CONNECT crates.io:443 HTTP/1.1\r\n\r\n")?;
                client.read_to_string(&mut answer)?;
                Ok(answer)
            })
        }

        /// Cancels the Run and waits for its end.
        async fn end(self) -> TestResult {
            let sending = self.run.cancel()?;
            self.run.marked("closed").await;
            self.run.passes(super::EXIT_GRACE + TICK).await?;
            tokio::time::resume();
            assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
            Ok(())
        }
    }

    /// How many connections the proxies of this process serve now, each on a
    /// thread of its own.
    fn connections() -> usize {
        let threads = fs::read_dir("/proc/self/task").into_iter().flatten();
        threads
            .flatten()
            .filter_map(|thread| fs::read_to_string(thread.path().join("comm")).ok())
            // The kernel keeps the first 15 bytes of a name.
            .filter(|name| name.trim_end() == "eawf-egress-con")
            .count()
    }

    /// [`STALLS_SOON`] where each registry host goes to review.
    fn strict_stalls_soon(more: &str) -> String {
        format!("{STALLS_SOON}{more}[jail]\nprofile = \"strict\"\n")
    }

    /// A [`Slow`] that lets `at_once` reviews end at a time.
    fn slow(at_once: usize) -> Arc<Slow> {
        Arc::new(Slow(
            tokio::sync::Semaphore::new(at_once),
            std::sync::atomic::AtomicUsize::new(0),
        ))
    }

    #[tokio::test]
    async fn a_worker_whose_connection_awaits_a_reviewer_is_not_stalled() -> TestResult {
        let reviewer = slow(0);
        let script = format!("{TOLD}exec sleep 600");
        let silent = Silent::new(&script, &strict_stalls_soon(""), reviewer.clone()).await?;
        let connection = silent.asks();
        standing(|| reviewer.1.load(super::Ordering::SeqCst) == 1).await;
        silent.run.settled().await?;

        silent.run.passes(Duration::from_secs(200)).await?;
        assert_eq!(silent.run.stalls()?, 0, "stalled as it waits for the hub");
        reviewer.0.add_permits(1);
        standing(|| connection.is_finished()).await;
        silent.run.settled().await?;
        silent.run.passes(Duration::from_secs(50)).await?;
        assert_eq!(silent.run.stalls()?, 0, "the wait counted as silence");
        silent.run.passes(Duration::from_secs(11)).await?;
        silent.run.recorded("run.stall", |_| true).await;
        silent.end().await
    }

    #[tokio::test]
    async fn connections_no_reviewer_is_there_for_do_not_put_off_the_stall() -> TestResult {
        let script = format!("{TOLD}exec sleep 600");
        let silent = Silent::new(&script, &strict_stalls_soon(""), slow(1)).await?;
        for _ in 0..2 {
            let connection = silent.asks();
            standing(|| connection.is_finished()).await;
            silent.run.settled().await?;
            assert_eq!(silent.run.stalls()?, 0, "stalled before the mark");
            silent.run.passes(Duration::from_secs(50)).await?;
        }
        silent.run.recorded("run.stall", |_| true).await;
        silent.end().await
    }

    /// The second connection waits from 200 s to 500 s, beside the first at
    /// first.
    #[tokio::test]
    async fn overlapping_reviews_put_off_the_stall_for_300_s_and_the_wall_time_not_at_all()
    -> TestResult {
        let reviewer = slow(0);
        let script = format!("{TOLD}exec sleep 600");
        let layer = strict_stalls_soon("wall_seconds = 450\n");
        let silent = Silent::new(&script, &layer, reviewer.clone()).await?;
        let _first = silent.asks();
        standing(|| reviewer.1.load(super::Ordering::SeqCst) == 1).await;
        silent.run.settled().await?;
        silent.run.passes(Duration::from_secs(200)).await?;
        let second = silent.asks();
        standing(|| connections() >= 2).await;
        silent.run.settled().await?;
        silent.run.passes(Duration::from_secs(101)).await?;
        standing(|| reviewer.1.load(super::Ordering::SeqCst) == 2).await;
        silent.run.passes(Duration::from_secs(54)).await?;
        assert_eq!(silent.run.stalls()?, 0, "stalled before the bound");
        silent.run.passes(Duration::from_secs(10)).await?;
        standing(|| silent.run.stalls().is_ok_and(|stalls| stalls == 1)).await;

        silent.run.passes(Duration::from_secs(84)).await?;
        assert_eq!(silent.run.stalls()?, 1, "cancelled before the wall time");
        silent.run.passes(Duration::from_secs(2)).await?;
        standing(|| silent.run.stalls().is_ok_and(|stalls| stalls == 2)).await;
        tokio::time::resume();
        let ended = silent.run.fixture.ended(&silent.run.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        standing(|| second.is_finished()).await;
        Ok(())
    }

    /// Three reviewer Runs in a row give no verdict in time: ones that said
    /// hello stop the Run, ones that never did not.
    #[tokio::test]
    async fn a_reviewer_run_that_hangs_counts_as_a_denial_only_after_its_hello() -> TestResult {
        for (greets, phase) in [(true, "hello"), (false, "spawned")] {
            let hello = if greets {
                r#""$0" no_report < /dev/null 2> /dev/null | head -n 1;"#
            } else {
                ""
            };
            let script = format!(
                r#"[ "$EAWF_RUN" = RUN-00000001 ] || {{ {hello} exec sleep 600; }}
{TOLD}exec sleep 600"#
            );
            let reviewer = Arc::new(crate::jail::review::RunReviewer);
            let silent = Silent::new(&script, &strict(), reviewer).await?;
            let fixture = &silent.run.fixture;
            let has = |kind: &str, run: &str, field: &str, value: &str| {
                fixture
                    .of(kind, run)
                    .is_ok_and(|rows| rows.iter().any(|row| row[field] == value))
            };
            for reviewer in ["RUN-00000002", "RUN-00000003", "RUN-00000004"] {
                let connection = silent.asks();
                standing(|| has("run.phase", reviewer, "phase", phase)).await;
                silent.run.settled().await?;
                silent
                    .run
                    .passes(crate::jail::review::REVIEW_LIMIT + TICK)
                    .await?;
                standing(|| connection.is_finished()).await;
                silent.run.settled().await?;
                silent.run.passes(super::EXIT_GRACE + TICK).await?;
                // The hub asks on its clock whether the killed worker is gone.
                while !has("run.status", reviewer, "status", "CANCELLED") {
                    silent.run.passes(super::EXIT_POLL).await?;
                }
            }
            if greets {
                tokio::time::resume();
                let ended = fixture.ended(&silent.run.run).await?;
                assert_eq!(ended["status"], "CANCELLED", "{ended}");
                let errors = fixture.of("run.error", &silent.run.run)?;
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0]["code"], "reviewer_denial_limit", "{errors:?}");
                assert_eq!(question_sets(fixture)?, 1);
            } else {
                assert_eq!(question_sets(fixture)?, 0);
                assert!(fixture.of("run.error", &silent.run.run)?.is_empty());
                silent.end().await?;
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_run_ends_the_review_its_proxy_waits_for() -> TestResult {
        let fixture = Fixture::new(scenario("sleep")?, &strict()).await?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
            .await?;
        let socket = super::proxy_socket(&fixture.run_home(&run), super::PROXY_SOCKET);
        let reviewer = "RUN-00000002";
        let cancelled = async {
            fixture
                .wait_for("run.phase", reviewer, |phase| phase["phase"] == "hello")
                .await?;
            fixture
                .control(&run, json!({"control": "cancel"}), "cancel")
                .await
        };

        let (answer, cancelled) = tokio::join!(connect_reply(socket, "index.crates.io"), cancelled);

        cancelled?;
        let answer = answer?;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert_eq!(fixture.ended(&run).await?["status"], "CANCELLED");
        let ends: Vec<String> = fixture
            .records()?
            .iter()
            .filter(|record| {
                record["kind"] == "run.status" && record["data"]["status"] == "CANCELLED"
            })
            .filter_map(|record| record["data"]["run"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(ends, [reviewer, run.as_str()]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denial_unrecorded_ends_the_run_no_report() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?;
        // The worker edits a file and reports it, as a Run whose work is
        // committed does. Between the hub's answer to its first request and
        // the one to its second, a folder stands in the place of the run
        // log's file, so the row of that refusal cannot be written.
        let script = format!(
            r#"
judge() {{
  printf '{{"kind":"guard.judge","id":%s,"run":"%s","tool":"Bash","class":"%s","target_class":"hub","input_digest":"sha256:%064d"}}\n' "$1" "$EAWF_RUN" "$2" 0
  IFS= read -r answer
  printf '%s\n' "$answer" >> '{dir}/answers'
}}
printf 'listed\n' > listed.txt
"$0" report < /dev/null | sed 's/"changed_paths":\[\]/"changed_paths":["listed.txt"]/' > '{dir}/lines'
head -n 1 '{dir}/lines'
judge 1 hub.read_tool
file=$(echo "$(cat '{dir}/log')"/run-*.jsonl)
mv "$file" '{dir}/kept'
mkdir "$file"
judge 2 git.write
rmdir "$file"
mv '{dir}/kept' "$file"
echo done > '{dir}/restored'
tail -n +2 '{dir}/lines'
"#,
            dir = dir.display()
        );
        let fixture = Fixture::new(shell_worker(&script)?, SUBSCRIPTION).await?;
        let log = repo_at(&fixture.main).runtime_path(RuntimeKind::Log);
        fs::write(dir.join("log"), log.to_str().ok_or("not UTF-8")?)?;
        let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        let run = run_in_batch(&fixture, "BAT-0001").await?;
        let deadline = std::time::Instant::now() + RECORD_WAIT;
        while !dir.join("restored").exists() {
            assert!(std::time::Instant::now() < deadline, "no log came back");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        assert_eq!(ended["exit_class"], "no_report", "{ended}");
        let answers = fs::read_to_string(dir.join("answers"))?;
        let refused: Value = serde_json::from_str(answers.lines().nth(1).ok_or("one answer")?)?;
        assert_eq!(refused["reply"]["judgement"]["decision"], "deny");
        let rows = fixture.of("sandbox_decision", &run)?;
        assert_eq!(rows.len(), 1, "the refusal has no row: {rows:?}");
        assert_eq!(rows[0]["decision"], "allow", "{rows:?}");
        let reports = fixture.of("run.report", &run)?;
        assert_eq!(reports.len(), 1, "the report was valid: {reports:?}");
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "denial_unrecorded", "{errors:?}");
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
        assert!(steps_after_report(&fixture, &run)?.is_empty());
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_with_an_api_key_beside_the_plan_login_opens_no_run() -> TestResult {
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            workers
                .env
                .insert("ANTHROPIC_API_KEY".into(), "value".into());
        })
        .await?;

        let refused = fixture.dispatch("dispatch").await?;

        assert_eq!(codes(&refused), ["auth_source_mismatch"], "{refused}");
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
    async fn a_fallback_from_an_unavailable_provider_names_it_and_opens_no_login_question()
    -> TestResult {
        let codex = fake_codex()?;
        let layer =
            format!("{SUBSCRIPTION}[routing.fallback]\non = [\"unavailable\"]\nto = [\"codex\"]\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| {
            with_codex(workers, &codex).unwrap();
            workers.certified = vec![Provider::Codex];
        })
        .await?;

        let run = fixture.run().await?;

        assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
        let launch = fixture.of("run.launch", &run)?;
        assert_eq!(launch[0]["provider"], "codex", "{launch:?}");
        assert_eq!(launch[0]["fallback"], "unavailable", "{launch:?}");
        no_login_question(&fixture).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_set_to_none_answers_the_session_and_opens_no_login_question() -> TestResult {
        let layer = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"none\"\n";
        let fixture = Fixture::new(Launcher::Drivers, layer).await?;

        let answer = fixture.dispatch("dispatch").await?;

        assert_eq!(
            answer["driver_fallback"],
            json!({"driver": "session", "cause": "login_none"}),
            "{answer}"
        );
        no_login_question(&fixture).await
    }

    /// Checks that no login question opened and none is being raised.
    async fn no_login_question(fixture: &Fixture) -> TestResult {
        drop(fixture.hub.workers.raising_login.lock().await);
        let records = fixture.records()?;
        assert!(
            records
                .iter()
                .all(|record| record["kind"] != "question.set"),
            "a login question opened"
        );
        Ok(())
    }

    /// A user layer whose Tasks run on Codex.
    const ON_CODEX: &str = "schema_version = \"2.0\"\n[routing.routes]\n\
         implement = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n\
         [routing.fallback]\non = [\"unavailable\"]\nto = [\"codex\"]\n";

    /// [`ON_CODEX`] on an API key.
    fn on_codex_key() -> String {
        format!("{ON_CODEX}[accounts.codex]\nauth = \"api_key\"\n")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_codex_run_on_an_api_key_the_hub_does_not_have_is_refused_before_launch() -> TestResult
    {
        let codex = fake_codex()?;
        for key in [None, Some("")] {
            let fixture = Fixture::with(Launcher::Drivers, &on_codex_key(), |workers| {
                with_codex(workers, &codex).unwrap();
                if let Some(key) = key {
                    workers.env.insert("OPENAI_API_KEY".into(), key.into());
                }
            })
            .await?;
            let refused = fixture.dispatch("dispatch").await?;
            assert_eq!(codes(&refused), ["login_missing"], "{key:?}: {refused}");
            let error = &refused["errors"][0];
            let message = error["message"].as_str().unwrap_or_default();
            assert!(message.contains("sets no OPENAI_API_KEY"), "{message}");
            assert!(message.contains("reads it at its start"), "{message}");
            let fix = error["remediation"].as_str().unwrap_or_default();
            assert!(fix.contains("set OPENAI_API_KEY"), "{fix}");
            assert!(
                fixture
                    .records()?
                    .iter()
                    .all(|record| record["kind"] != "run.open"),
                "no Run opened"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fallback_to_a_codex_api_key_the_hub_does_not_have_is_skipped() -> TestResult {
        let codex = fake_codex()?;
        let layer = "schema_version = \"2.0\"\n[accounts.codex]\nauth = \"api_key\"\n";
        let fixture = Fixture::with(Launcher::Drivers, layer, |workers| {
            with_codex(workers, &codex).unwrap();
        })
        .await?;
        let answer = fixture.dispatch("dispatch").await?;
        assert_eq!(
            answer["driver_fallback"],
            json!({"driver": "session", "cause": "login_unset"}),
            "{answer}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_run_moved_to_a_codex_api_key_the_hub_does_not_have_starts_no_worker()
    -> TestResult {
        let codex = fake_codex()?;
        let fixture = Fixture::with(Launcher::Drivers, ON_CODEX, |workers| {
            with_codex(workers, &codex).unwrap();
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let mut start = crate::ops::dispatch::start_for(
            &fixture.hub,
            &state,
            &TASK.parse()?,
            run.clone(),
            true,
        )
        .await
        .map_err(|no_start| format!("{no_start:?}"))?;
        start.auth = LoginAuth::ApiKey;
        let super::Channels {
            controls,
            status,
            entry: _live,
        } = fixture.hub.workers.register(&run, state.project());

        let retry = super::supervise(&fixture.hub, &state, start, controls, &status).await;

        assert!(retry.is_none(), "a missing key is not retried");
        assert_eq!(fixture.ended(run.as_str()).await?["status"], "FAILED");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "login_missing");
        assert!(
            fixture
                .of("run.phase", run.as_str())?
                .iter()
                .all(|phase| phase["phase"] != "spawned")
        );
        Ok(())
    }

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

    /// A made-up token for the tests that look for it, joined at run time.
    fn made_up(name: &str) -> String {
        ["sk-", "ant-", "oat", "01-", name].concat()
    }

    /// Adds a line with the Claude token of its environment to the file
    /// `$1` names, then plays the scenario `$2` of the fake worker `$0`.
    const TOKEN_TAKER: &str = r#"echo "token=$CLAUDE_CODE_OAUTH_TOKEN" >> "$1"; exec "$0" "$2""#;

    /// The worker of [`TOKEN_TAKER`] that writes to `seen` and plays
    /// `scenario`.
    fn token_taker(seen: &Path, scenario: &str) -> Result<Launcher, Box<dyn Error>> {
        let Launcher::Program(mut worker) = shell_worker(TOKEN_TAKER)? else {
            return Err("the worker is no program".into());
        };
        worker.args.extend([seen.into(), scenario.into()]);
        Ok(Launcher::Program(worker))
    }

    /// Checks that `text` names both commands that give eawf a token.
    fn names_both_commands(text: &str) {
        for command in ["claude setup-token", "eawf setup --claude-token"] {
            assert!(text.contains(command), "{command}: {text}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_login_token_saved_while_the_hub_runs_is_used_by_the_next_launch() -> TestResult
    {
        let seen = tempfile::NamedTempFile::new()?;
        let fixture = Fixture::with(
            token_taker(seen.path(), "report")?,
            SUBSCRIPTION,
            |workers| {
                fs::remove_file(&workers.claude_token).unwrap();
                // The operator's own login and the hub's own variable do not
                // stand in for the saved token.
                let own = workers.operator_home.join(".claude");
                fs::create_dir_all(&own).unwrap();
                fs::write(own.join(".credentials.json"), "{}").unwrap();
                let name = "CLAUDE_CODE_OAUTH_TOKEN";
                workers.env.insert(name.into(), "of the hub".into());
            },
        )
        .await?;
        let file = &fixture.hub.workers.claude_token;
        for (key, text) in [
            ("missing", None),
            ("empty", Some("")),
            ("spaced", Some("made up")),
        ] {
            if let Some(text) = text {
                fs::write(file, text)?;
            }
            let refused = fixture.dispatch(key).await?;
            assert_eq!(codes(&refused), ["login_missing"], "{key}: {refused}");
            let error = &refused["errors"][0];
            names_both_commands(error["message"].as_str().unwrap_or_default());
            names_both_commands(error["remediation"].as_str().unwrap_or_default());
            assert!(!refused.to_string().contains("made up"), "{refused}");
        }
        assert!(
            fixture
                .records()?
                .iter()
                .all(|record| record["kind"] != "run.open")
        );

        let mut saw = String::new();
        for key in ["first", "second"] {
            let token = made_up(key);
            fs::write(file, &token)?;
            let answer = fixture.dispatch(key).await?;
            let run = answer["run"]
                .as_str()
                .ok_or_else(|| format!("no Run: {answer}"))?;
            assert_eq!(fixture.ended(run).await?["status"], "COMPLETED");
            saw = format!("{saw}token={token}\n");
            // No message shows what was seen, as a leak would be in it.
            assert!(fs::read_to_string(seen.path())? == saw, "the {key} launch");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_token_gone_between_dispatch_and_launch_starts_no_worker() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let start = crate::ops::dispatch::start_for(
            &fixture.hub,
            &state,
            &TASK.parse()?,
            run.clone(),
            true,
        )
        .await
        .map_err(|no_start| format!("{no_start:?}"))?;
        fs::remove_file(&fixture.hub.workers.claude_token)?;
        let super::Channels {
            controls,
            status,
            entry: _live,
        } = fixture.hub.workers.register(&run, state.project());

        let retry = super::supervise(&fixture.hub, &state, start, controls, &status).await;

        assert!(retry.is_none(), "a missing token is not retried");
        assert_eq!(fixture.ended(run.as_str()).await?["status"], "FAILED");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "login_missing");
        names_both_commands(errors[0]["message"].as_str().unwrap_or_default());
        let phases = fixture.of("run.phase", run.as_str())?;
        assert!(
            phases.iter().all(|phase| phase["phase"] != "spawned"),
            "{phases:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fall_back_to_claude_without_a_login_token_is_skipped() -> TestResult {
        // No codex is on the hub's `PATH`, so the route falls back.
        let layer = format!(
            "{SUBSCRIPTION}[routing.routes]\n\
             implement = {{ provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }}\n\
             [routing.fallback]\non = [\"unavailable\"]\nto = [\"claude\"]\n"
        );
        let fake = crate::worker::claude_sdk::tests::FakeInstall::new(true)?;
        let install = fake.install.clone();
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| {
            workers.claude_sdk = install;
        })
        .await?;
        let file = &fixture.hub.workers.claude_token;
        let token = fs::read(file)?;
        fs::remove_file(file)?;
        let without = fixture.dispatch("without").await?;
        assert_eq!(without["run"], Value::Null, "{without}");
        assert_ne!(codes(&without), ["login_missing"], "{without}");

        fs::write(file, token)?;
        let answer = fixture.dispatch("with").await?;
        let run = answer["run"]
            .as_str()
            .ok_or_else(|| format!("no Run: {answer}"))?;
        fixture.ended(run).await?;
        assert_eq!(fixture.of("run.launch", run)?[0]["provider"], "claude");
        Ok(())
    }

    /// Every file below `folder` whose bytes hold `text`; links are not
    /// followed. A file or folder that goes away meanwhile is passed over, as
    /// a retry Run may work there and git removes its lock files.
    pub(crate) fn files_with(folder: &Path, text: &str) -> std::io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut folders = vec![folder.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let Some(entries) = unless_gone(fs::read_dir(folder))? else {
                continue;
            };
            for entry in entries {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    folders.push(entry.path());
                } else if kind.is_file()
                    && let Some(bytes) = unless_gone(fs::read(entry.path()))?
                    && bytes
                        .windows(text.len())
                        .any(|bytes| bytes == text.as_bytes())
                {
                    found.push(entry.path());
                }
            }
        }
        Ok(found)
    }

    /// What `read` gave; `None` when the file or folder is not there.
    fn unless_gone<T>(read: std::io::Result<T>) -> std::io::Result<Option<T>> {
        match read {
            Ok(read) => Ok(Some(read)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The fixture's folder holds the repository with its state and the hub
    /// home. The Runs play on this test's one thread, whose log is kept down
    /// to the trace level.
    #[tokio::test]
    async fn claude_token_is_in_no_file_and_no_log_line_after_a_good_and_a_failed_run() -> TestResult
    {
        for (scenario, status) in [("report", "COMPLETED"), ("crash", "FAILED")] {
            let log = Log::default();
            let writer = log.clone();
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            let token = made_up("swept");
            let seen = tempfile::NamedTempFile::new()?;
            let launcher = token_taker(seen.path(), scenario)?;
            let fixture = Fixture::with(launcher, SUBSCRIPTION, |workers| {
                fs::write(&workers.claude_token, &token).unwrap();
            })
            .await?;
            tracing::trace!("the log is kept");

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], status);
            let taken = fs::read_to_string(seen.path())?;
            assert!(
                taken.contains(&token),
                "{scenario}: no worker had the token"
            );
            let base = fixture.main.parent().ok_or("no parent")?;
            let file = &fixture.hub.workers.claude_token;
            assert_eq!(
                &files_with(base, &token)?,
                std::slice::from_ref(file),
                "{scenario}"
            );
            let shown = format!("{:?}", fixture.hub.workers);
            for (what, text) in [("log", log.text()), ("workers", shown)] {
                assert!(
                    !text.is_empty() && !text.contains(&token),
                    "{scenario}: {what}"
                );
            }
        }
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

    /// Dispatches on a hub whose operator's home is `home` of the main
    /// checkout, and returns the answer with the fixture.
    async fn dispatched_with_home(
        user_layer: &str,
        home: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    ) -> Result<(Fixture, Value), Box<dyn Error>> {
        let mut made = Ok(());
        let codex = fake_codex()?;
        let fixture = Fixture::with(scenario("report")?, user_layer, |workers| {
            made = home(&workers.operator_home.with_file_name("ABC")).and_then(|home| {
                workers.operator_home = home;
                with_codex(workers, &codex)
            });
        })
        .await?;
        made?;
        let answer = fixture.dispatch("dispatch").await?;
        Ok((fixture, answer))
    }

    /// Checks that `message` names the main checkout of `fixture`, why it
    /// is refused and what repairs it.
    fn names_the_checkout(fixture: &Fixture, message: &str) {
        for named in [
            &format!("{} ", fixture.main.display()),
            "read your logins and keys",
            "register a repository in a folder of its own",
        ] {
            assert!(message.contains(named), "{named}: {message}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_that_is_or_holds_the_operator_home_starts_no_run() -> TestResult {
        fn itself(main: &Path) -> std::io::Result<PathBuf> {
            Ok(main.to_path_buf())
        }
        fn above(main: &Path) -> std::io::Result<PathBuf> {
            let home = main.join("people/operator");
            fs::create_dir_all(&home)?;
            Ok(home)
        }
        fn linked(main: &Path) -> std::io::Result<PathBuf> {
            let link = main.with_file_name("linked");
            std::os::unix::fs::symlink(main, &link)?;
            Ok(link)
        }
        for layer in [SUBSCRIPTION, ON_CODEX] {
            for home in [itself, above, linked] {
                let (fixture, refused) = dispatched_with_home(layer, home).await?;
                // No fall-back takes the Task: every provider's jail would
                // show the folder.
                assert_eq!(codes(&refused), ["jail_unavailable"], "{refused}");
                let message = refused["errors"][0]["message"].as_str().unwrap_or("");
                names_the_checkout(&fixture, message);
                assert!(
                    fixture
                        .records()?
                        .iter()
                        .all(|record| record["kind"] != "run.open"),
                    "no Run opened"
                );
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_below_the_operator_home_starts_a_run() -> TestResult {
        let (fixture, answer) = dispatched_with_home(SUBSCRIPTION, |main| {
            Ok(main.parent().unwrap_or(main).to_path_buf())
        })
        .await?;
        assert_eq!(codes(&answer), [""; 0], "{answer}");
        assert_eq!(fixture.ended("RUN-00000001").await?["status"], "COMPLETED");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_that_is_the_operator_home_starts_no_reviewer_run() -> TestResult {
        use crate::jail::review::ReviewerRun;
        use eawf_jail::activity::Activity;
        use eawf_jail::policy::{JailPolicy, Profile};
        use eawf_model::keys::TaskKey;
        use std::sync::OnceLock;

        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            workers.operator_home = workers.operator_home.with_file_name("ABC");
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let requesting: RunKey = "RUN-00000001".parse()?;
        let task: TaskKey = TASK.parse()?;
        let greeted = Arc::new(OnceLock::new());
        let (summary, _verdict) = tokio::sync::oneshot::channel();
        let asked = ReviewerRun {
            requesting: requesting.clone(),
            policy: JailPolicy::compile(
                Profile::Standard,
                Activity::Review,
                &RunBinding::Task(task.clone()),
            ),
            task,
            max_turns: 1,
            estimate_mb: 1,
            prompt: "review".to_owned(),
            greeted: Arc::clone(&greeted),
        };
        let review = super::Review {
            of: requesting,
            tree: None,
            greeted,
            waits: false,
            lost: Arc::default(),
            summary,
        };

        let refused = crate::ops::dispatch::start_review(
            &fixture.hub,
            &state,
            "RUN-00000002".parse()?,
            asked,
            review,
        )
        .await;

        let refused = format!("{:?}", refused.err().ok_or("the reviewer would start")?);
        names_the_checkout(&fixture, &refused);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_run_whose_checkout_became_the_operator_home_starts_nothing() -> TestResult {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            let link = workers.operator_home.with_file_name("linked");
            symlink(&workers.operator_home, &link).unwrap();
            workers.operator_home = link;
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let start = crate::ops::dispatch::start_for(
            &fixture.hub,
            &state,
            &TASK.parse()?,
            run.clone(),
            true,
        )
        .await
        .map_err(|no_start| format!("{no_start:?}"))?;
        let link = &fixture.hub.workers.operator_home;
        fs::remove_file(link)?;
        symlink(&fixture.main, link)?;
        let super::Channels {
            controls,
            status,
            entry: _live,
        } = fixture.hub.workers.register(&run, state.project());

        let retry = super::supervise(&fixture.hub, &state, start, controls, &status).await;

        assert!(retry.is_none(), "the refusal is not retried");
        assert_eq!(fixture.ended(run.as_str()).await?["status"], "FAILED");
        let errors = fixture.of("run.error", run.as_str())?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "jail_unavailable");
        names_the_checkout(&fixture, errors[0]["message"].as_str().unwrap_or(""));
        // Neither the worker nor the hook's gate had a worktree to run in.
        assert!(!repo_at(&fixture.main).worktree("abc-0001").exists());
        Ok(())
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

    /// A worker that writes a file in its worktree and lists it in its
    /// report.
    fn editing_worker() -> Result<Launcher, Box<dyn Error>> {
        let script = r#"
printf 'listed\n' > listed.txt
"$0" report < /dev/null | sed 's/"changed_paths":\[\]/"changed_paths":["listed.txt"]/'
"#;
        Ok(Launcher::Program(WorkerProgram {
            program: "sh".into(),
            args: vec!["-c".into(), script.into(), fake_worker()?.into_os_string()],
            folders: Vec::new(),
            contract: None,
        }))
    }

    /// Installs `script` as the pre-commit hook of the checkout `main`.
    fn install_hook(main: &Path, script: &str) -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let hook = main.join(".git").join("hooks").join("pre-commit");
        fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
        fs::write(&hook, script)?;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// A user layer that sets the Claude login to an API key.
    const API_KEY: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"api_key\"\n";

    /// What the gate jail of the fixture's Task is made from, with no
    /// worker started.
    struct Gated {
        start: super::Start,
        folders: RunFolders,
        tree: eawf_git::worktree::TaskWorktree,
        writable: Writable,
        decisions: Arc<super::Decisions>,
    }

    impl Gated {
        async fn new(fixture: &Fixture) -> Result<Self, Box<dyn Error>> {
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let run: RunKey = "RUN-00000001".parse()?;
            let start = crate::ops::dispatch::start_for(
                &fixture.hub,
                &state,
                &TASK.parse()?,
                run.clone(),
                true,
            )
            .await
            .map_err(|no_start| format!("{no_start:?}"))?;
            let folders = RunFolders::create(&fixture.hub.workers.runs, state.project(), &run)?;
            let tree = eawf_git::worktree::ensure(
                &fixture.main,
                &repo_at(&fixture.main).worktree("abc-0001"),
                &start.task,
            )?;
            let decisions = super::Decisions::new(
                run,
                super::store_activity(start.activity),
                super::EMPTY_DIGEST.to_owned().try_into()?,
                state,
                folders.tmp.join(super::REFUSAL_FILE),
            );
            Ok(Self {
                writable: Writable::of(&folders, &tree)?,
                tree,
                start,
                folders,
                decisions: Arc::new(decisions),
            })
        }

        /// [`gate_jail`] over these folders.
        fn gate_jail(
            &self,
            fixture: &Fixture,
        ) -> Result<
            (
                super::GateJail,
                Option<eawf_jail::proxy::server::ProxyHandle>,
            ),
            eawf_jail::LaunchError,
        > {
            gate_jail(
                &fixture.hub.workers,
                &fixture.main,
                &self.folders.dir,
                &self.tree,
                (&fixture.project, &self.start.run),
                &super::gate_settings(&self.start),
                &self.decisions,
            )
        }
    }

    /// How long a session may take to judge one call: less than the time
    /// after which the test runner kills the test.
    const ANSWER_WAIT: Duration = Duration::from_secs(5);

    /// The one line a worker reads after it asked to call a tool of `class`,
    /// which the rules allow, in a session that records in `decisions`.
    async fn answer_to(
        fixture: &Fixture,
        gated: &Gated,
        decisions: &super::Decisions,
        class: &str,
    ) -> Result<Value, Box<dyn Error>> {
        use tokio::io::AsyncReadExt as _;

        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let start = &gated.start;
        let recorder = Recorder {
            state: &state,
            run: &start.run,
            limited: AtomicBool::new(false),
        };
        let reviews = super::Reviews::new(
            Arc::clone(&fixture.hub),
            Arc::clone(&state),
            (start.run.clone(), start.task.clone()),
            start.profile,
            None,
        );
        let mut channels = fixture.hub.workers.register(&start.run, state.project());
        let (input, mut worker) = tokio::io::duplex(4096);
        let scheduler = &fixture.hub.scheduler;
        let mut session = super::Session {
            recorder: &recorder,
            steps: None,
            decisions,
            reviews: &reviews,
            greeted: None,
            reviewer: false,
            profile: start.profile,
            auth: start.auth,
            provider: start.route.provider,
            stdin: Some(Box::new(input)),
            hello: None,
            provider_session: None,
            first_event_seen: false,
            report: None,
            controls: &mut channels.controls,
            cancel: None,
            kill_at: None,
            stop: None,
            error: None,
            observed: super::Observed::default(),
            token_cap: None,
            turns: None,
            salvage: false,
            steer: None,
            oom: None,
            state: &state,
            scheduler,
            stall: super::StallWatch::new(
                &scheduler.stalls,
                &fixture.hub.workers.user_config,
                start,
                state.project(),
            ),
            to_review: std::collections::VecDeque::new(),
        };
        let request = super::GuardJudge {
            id: 1,
            run: start.run.clone(),
            tool: "Bash".to_owned(),
            class: class.to_owned(),
            target_class: "manifest".to_owned(),
            input_digest: super::EMPTY_DIGEST.to_owned().try_into()?,
        };
        tokio::time::timeout(ANSWER_WAIT, session.judge(&request))
            .await
            .map_err(|_| "the session judges no call")?;
        // Closes the worker's input, so the read ends.
        drop(session);
        let mut line = String::new();
        tokio::time::timeout(ANSWER_WAIT, worker.read_to_string(&mut line))
            .await
            .map_err(|_| "the session holds the worker's input open")??;
        Ok(serde_json::from_str(&line)?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unwritten_allow_of_a_tool_call_reaches_the_worker_as_a_refusal() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let gated = Gated::new(&fixture).await?;
        let lost = super::Decisions::new(
            gated.start.run.clone(),
            super::store_activity(gated.start.activity),
            super::EMPTY_DIGEST.to_owned().try_into()?,
            Arc::new(crate::repo_state::RepoState::read_only(
                PROJECT.parse()?,
                repo_at(&fixture.main),
                crate::index::Index::default(),
            )),
            gated.folders.tmp.join(super::REFUSAL_FILE),
        );

        let refused = answer_to(&fixture, &gated, &lost, "deps.add").await?;
        let text = refused.to_string();
        assert!(text.contains("\"denied\":true"), "{text}");
        assert!(text.contains("\"rule_id\":\"deps.add\""), "{text}");
        assert!(text.contains("could not be recorded"), "{text}");
        let run = gated.start.run.as_str();
        assert_eq!(fixture.of("sandbox_decision", run)?, Vec::<Value>::new());

        let allowed = answer_to(&fixture, &gated, &gated.decisions, "deps.add").await?;
        assert!(!allowed.to_string().contains("denied"), "{allowed}");
        let rows = fixture.of("sandbox_decision", run)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["decision"], "allow");
        Ok(())
    }

    /// The steps the hub journalled for `run` after its `dispatched` and
    /// `reported`, which must be the first two.
    fn steps_after_report(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut steps = fixture.of("batch.step", run)?;
        let names: Vec<&Value> = steps.iter().take(2).map(|step| &step["step"]).collect();
        if names != ["dispatched", "reported"] {
            return Err(format!("{run} has other first steps: {steps:?}").into());
        }
        Ok(steps.split_off(2))
    }

    /// Dispatches the fixture's Task as a dispatch does, with the Run
    /// naming `batch` as the Task's Batch and the claim `listed.txt`.
    ///
    /// Returns the Run's key.
    async fn run_in_batch(fixture: &Fixture, batch: &str) -> Result<String, Box<dyn Error>> {
        plan(fixture, &[planned(TASK, &["listed.txt"])]).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run: RunKey = "RUN-00000001".parse()?;
        let mut start = crate::ops::dispatch::start_for(
            &fixture.hub,
            &state,
            &TASK.parse()?,
            run.clone(),
            true,
        )
        .await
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
        let channels = fixture.hub.workers.register(&run, state.project());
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
            ""
        );
        let head = git_out(&tree, &["rev-parse", "HEAD"])?;
        let steps = steps_after_report(&fixture, &run)?;
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0]["step"], "committed");
        assert_eq!(steps[0]["ref"]["sha"], head.trim());
        assert_eq!(steps[1]["step"], "gated");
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

    /// The row of the Task `key` of BAT-0001, PLANNED, which claims `claims`.
    pub(crate) fn planned(key: &str, claims: &[&str]) -> Value {
        json!({
            "key": key,
            "title": "Do the work",
            "kind": "feature",
            "origin": null,
            "intent": "The work.",
            "criteria": [{"id": "c1", "text": "it works", "gate_ids": ["G-01"]}],
            "write_claims": claims,
            "batch": "BAT-0001",
            "gates": [{"id": "G-01", "argv": ["true"]}],
            "status": "PLANNED",
        })
    }

    /// Files a plan in the fixture's repository whose Milestone and Batch are
    /// ACTIVE and whose Tasks are `tasks`, among them the fixture's own.
    pub(crate) async fn plan(fixture: &Fixture, tasks: &[Value]) -> TestResult {
        plan_numbered(fixture, 1, tasks).await
    }

    /// [`plan`] with the plan, the Milestone and the Batch of number `number`.
    async fn plan_numbered(fixture: &Fixture, number: u32, tasks: &[Value]) -> TestResult {
        let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        let applied: eawf_store::record::PlanApplied = serde_json::from_value(json!({
            "plan": format!("PRV-{number:04}"),
            "milestone": {
                "key": format!("MLS-{number:04}"),
                "track": "TRK-CORE",
                "title": "Ship the work",
                "description": "",
                "status": "ACTIVE",
                "branch": MILESTONE_BRANCH,
                "base": base.trim(),
            },
            "batches": [{
                "key": format!("BAT-{number:04}"),
                "milestone": format!("MLS-{number:04}"),
                "status": "ACTIVE",
                "title": "The work",
            }],
            "tasks": tasks,
            "cancelled": [],
        }))?;
        crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::PlanApplied(Box::new(applied)),
            })?
            .await?;
        Ok(())
    }

    /// Files a plan that takes the fixture's Task into BAT-0001 behind a
    /// Task that is not COMPLETED, so that no guard would let it start.
    pub(crate) async fn promote(fixture: &Fixture) -> TestResult {
        let mut task = planned(TASK, &["listed.txt"]);
        task["depends_on"] = json!(["ABC-0002"]);
        plan(fixture, &[task, planned("ABC-0002", &["docs"])]).await
    }

    /// The notice of a Run that gets no retry after [`promote`].
    pub(crate) const HELD_BY_THE_PLAN: &str = "ABC-0001 was not dispatched again after RUN-00000001 failed: a plan now holds ABC-0001 in BAT-0001; the Task is dispatched through the plan, with eawf run dispatch ABC-0001 once its guards hold";

    /// Dispatches the Task `key`, whose request has the key `request`.
    async fn dispatch_task(
        fixture: &Fixture,
        key: &str,
        request: &str,
    ) -> Result<Value, Box<dyn Error>> {
        fixture
            .call(
                "runtime.task.dispatch",
                json!({"task": key, "idempotency_key": request}),
            )
            .await
    }

    /// The statuses the hub gave the Task `key`, oldest first.
    pub(crate) fn statuses(
        fixture: &Fixture,
        key: &str,
    ) -> Result<Vec<&'static str>, Box<dyn Error>> {
        use eawf_model::status::Lifecycle as _;

        Ok(eawf_store::committed::read(&repo_at(&fixture.main))?
            .state
            .into_iter()
            .filter_map(|record| match record.payload {
                eawf_store::record::Payload::Inline(Body::TaskStatus(set))
                    if set.task.as_str() == key =>
                {
                    Some(set.status.as_str())
                }
                eawf_store::record::Payload::Inline(_)
                | eawf_store::record::Payload::Blob { .. } => None,
            })
            .collect())
    }

    /// Waits until the hub gave the Task `key` the statuses `expected` in
    /// turn, and no other.
    pub(crate) async fn moved_through(
        fixture: &Fixture,
        key: &str,
        expected: &[&str],
    ) -> TestResult {
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        loop {
            let found = statuses(fixture, key)?;
            if found == expected {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline || !expected.starts_with(&found) {
                return Err(format!("{key} moved through {found:?}, not {expected:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Waits until the worker of `run` says hello.
    async fn at_work(fixture: &Fixture, run: &str) -> TestResult {
        fixture
            .wait_for("run.phase", run, |data| data["phase"] == "hello")
            .await
            .map(drop)
    }

    pub(crate) mod dispatch_guards {
        use super::*;

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn tasks_with_claims_beside_each_other_run_together() -> TestResult {
            let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
            plan(
                &fixture,
                &[
                    planned("ABC-0001", &["src/a"]),
                    planned("ABC-0002", &["src/ab"]),
                ],
            )
            .await?;
            for key in ["ABC-0001", "ABC-0002"] {
                let answer = dispatch_task(&fixture, key, key).await?;
                let run = answer["run"].as_str().ok_or(format!("{answer}"))?;
                at_work(&fixture, run).await?;
                assert_eq!(statuses(&fixture, key)?, ["CLAIMED", "RUNNING"]);
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_exclusive_task_of_another_milestone_holds_none() -> TestResult {
            let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
            plan(&fixture, &[planned("ABC-0001", &["src/a"])]).await?;
            let mut other = planned("ABC-0002", &["src/b"]);
            other["batch"] = json!("BAT-0002");
            other["exclusive"] = json!(true);
            other["status"] = json!("RUNNING");
            plan_numbered(&fixture, 2, &[other]).await?;

            let run = fixture.run().await?;

            at_work(&fixture, &run).await
        }

        /// The proposal `key` for MLS-0001, a child of `parent`, which drops
        /// the Tasks `dropped` and adds nothing.
        pub(crate) fn proposal(key: &str, parent: Option<&str>, dropped: &[&str]) -> Value {
            let urn = |kind: &str, key: &str| ["eawf", "://ABC/", kind, "/", key].concat();
            let dropped: Vec<Value> = dropped
                .iter()
                .map(|task| json!({"task_ref": urn("task", task), "reason": "not needed"}))
                .collect();
            json!({
                "key": key,
                "author": {"principal_kind": "service", "principal_id": "ABC-PLANNER"},
                "parent_key": parent,
                "body": {
                    "milestone_urn": urn("milestone", "MLS-0001"),
                    "milestone": {
                        "key": "MLS-0001",
                        "primary_track_ref": urn("track", "TRK-CORE"),
                        "title": "Ship the work",
                        "description": "",
                        "outcome": "The work is done.",
                        "appetite": "S",
                        "target_date": null,
                        "exclusions": [],
                        "acceptance_journey": [],
                    },
                    "batches": [],
                    "tasks": [],
                    "dropped_tasks": dropped,
                },
            })
        }

        /// A plan drops only a PLANNED Task, and a dispatch claims it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_plan_drops_no_task_whose_run_is_queued_or_running() -> TestResult {
            let layer = format!("{SUBSCRIPTION}[hub]\nmax_runs = 1\n");
            let fixture = Fixture::new(scenario("sleep")?, &layer).await?;
            let other = fixture.beside("DEF").await?;
            let first = other.run().await?;
            at_work(&other, &first).await?;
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
            let parent = proposal("PRV-0001", None, &[]);
            crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?
                .submit(NewRecord {
                    actor: "hub".to_owned(),
                    body: Body::PlanSubmitted(eawf_store::record::PlanSubmitted {
                        request: RequestStamp::new("submit", "parent", &json!({}))?,
                        status: eawf_model::status::PlanRevisionStatus::Validated,
                        proposal: Box::new(serde_json::from_value(parent)?),
                    }),
                })?
                .await?;
            plan(&fixture, &[planned(TASK, &["src"])]).await?;
            let drops = || {
                fixture.call(
                    "planning.plan_revision.submit",
                    json!({
                        "proposal": proposal("PRV-0002", Some("PRV-0001"), &[TASK]),
                        "actor": "ABC-PLANNER",
                        "idempotency_key": "drop",
                        "dry_run": true,
                    }),
                )
            };
            let answer = drops().await?;
            assert_eq!(answer["status"], "ok", "no Run yet: {answer}");

            let run = fixture.run().await?;
            assert!(fixture.of("run.status", &run)?.is_empty(), "it waits");
            let queued = drops().await?;
            other
                .control(&first, json!({"control": "cancel"}), "cancel")
                .await?;
            at_work(&fixture, &run).await?;
            let running = drops().await?;

            for (answer, is) in [(queued, "CLAIMED"), (running, "RUNNING")] {
                assert_eq!(codes(&answer), ["transition_guard_failed"], "{answer}");
                let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
                assert!(
                    message.starts_with(&format!("{TASK} is {is}, ")),
                    "{message}"
                );
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn overlapping_claims_exclude_each_other_across_milestones() -> TestResult {
            let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
            plan(&fixture, &[planned("ABC-0001", &["src/a"])]).await?;
            let mut other = planned("ABC-0002", &["src/a/b.rs"]);
            other["batch"] = json!("BAT-0002");
            other["status"] = json!("RUNNING");
            plan_numbered(&fixture, 2, &[other]).await?;

            let answer = fixture.dispatch("dispatch").await?;

            assert_eq!(answer["errors"][0]["guard"], "claims_free", "{answer}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn one_of_two_requests_for_overlapping_tasks_passes() -> TestResult {
            let fixture = Fixture::new(scenario("sleep")?, SUBSCRIPTION).await?;
            plan(
                &fixture,
                &[
                    planned("ABC-0001", &["src/a"]),
                    planned("ABC-0002", &["src/a/b.rs"]),
                ],
            )
            .await?;

            let (one, two) = tokio::join!(
                dispatch_task(&fixture, "ABC-0001", "one"),
                dispatch_task(&fixture, "ABC-0002", "two"),
            );

            let answers = [one?, two?];
            let refused: Vec<&Value> = answers
                .iter()
                .filter(|answer| answer["status"] == "refused")
                .collect();
            assert_eq!(refused.len(), 1, "{answers:?}");
            assert_eq!(refused[0]["errors"][0]["guard"], "claims_free");
            let mut moved = [
                statuses(&fixture, "ABC-0001")?.len(),
                statuses(&fixture, "ABC-0002")?.len(),
            ];
            moved.sort_unstable();
            assert_eq!(moved[0], 0, "the refused Task keeps its status");
            assert!(moved[1] > 0, "the other one is claimed");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_task_without_a_batch_is_dispatched_with_no_guard_and_no_move() -> TestResult {
            let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;

            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            assert!(statuses(&fixture, TASK)?.is_empty());
            assert!(fixture.of("batch.step", &run)?.is_empty());
            Ok(())
        }
    }

    mod task_status_moves {
        use super::*;

        /// A fixture whose Task is planned in BAT-0001 with the claim
        /// `listed.txt`.
        async fn in_batch(launcher: Launcher) -> Result<Fixture, Box<dyn Error>> {
            let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
            plan(&fixture, &[planned(TASK, &["listed.txt"])]).await?;
            Ok(fixture)
        }

        /// The names of the steps journalled for `run`, oldest first.
        fn steps(fixture: &Fixture, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            let steps = fixture.of("batch.step", run)?;
            Ok(steps.iter().map(|step| step["step"].clone()).collect())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn claim_and_run_a_task_whose_commit_names_its_batch() -> TestResult {
            let fixture = in_batch(editing_worker()?).await?;
            let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;

            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
            moved_through(&fixture, TASK, &moves).await?;
            let tree = repo_at(&fixture.main).worktree("abc-0001");
            assert_eq!(
                git_out(&tree, &["log", "-1", "--format=%(trailers:only,unfold)"])?,
                "Batch: BAT-0001\nTask: ABC-0001\n\n"
            );
            assert_eq!(
                steps(&fixture, &run)?,
                ["dispatched", "reported", "committed", "gated"]
            );
            let steps = fixture.of("batch.step", &run)?;
            assert_eq!(steps[0]["ref"]["head"], base.trim());
            assert_eq!(steps[1]["ref"]["verdict"], "pass");
            assert_eq!(steps[3]["ref"]["commit"], steps[2]["ref"]["sha"]);
            Ok(())
        }

        /// A fixture whose Task is planned as [`in_batch`] does with the gates
        /// `gates`, each a shell script, under the user layer `user`.
        async fn with_gates(user: &str, gates: &[&str]) -> Result<Fixture, Box<dyn Error>> {
            let fixture = Fixture::new(editing_worker()?, user).await?;
            let mut task = planned(TASK, &["listed.txt"]);
            let gates = gates.iter().zip(1..).map(|(script, number)| {
                json!({"id": format!("G-{number:02}"), "argv": ["sh", "-c", script]})
            });
            task["gates"] = gates.collect();
            plan(&fixture, &[task]).await?;
            Ok(fixture)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn gate_run_fails_the_task_and_not_the_run_of_a_failed_gate() -> TestResult {
            // The second gate finds the committed work.
            let fixture = with_gates(SUBSCRIPTION, &["exit 1", "test -e listed.txt"]).await?;
            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            let steps = steps_after_report(&fixture, &run)?;
            assert_eq!(steps[1]["ref"]["passed"], false, "{steps:?}");
            assert_eq!(steps[1]["ref"]["failed"], json!(["G-01"]), "{steps:?}");
            Ok(())
        }

        /// The gate keeps the log as it is while the first gate runs, and the
        /// next hub starts from that one. Its worker does the work and lists
        /// the committed file again.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn gate_repeat_after_a_restart_proves_the_commit_a_worker_reports_again() -> TestResult
        {
            let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
            let log = repo_at(&fixture.main).runtime_path(eawf_layout::RuntimeKind::Log);
            let base = fixture.main.parent().ok_or("no parent")?;
            let (kept, ran) = (base.join("kept-log"), base.join("gate-ran"));
            let gate = format!(
                "test -e listed.txt && echo ran >> '{ran}' && {{ [ -e '{kept}' ] || cp -R '{log}' '{kept}'; }}",
                ran = ran.display(),
                kept = kept.display(),
                log = log.display()
            );
            let mut task = planned(TASK, &["listed.txt"]);
            task["gates"] = json!([{"id": "G-01", "argv": ["sh", "-c", gate]}]);
            plan(&fixture, &[task]).await?;
            let head = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
            let run = fixture.run().await?;
            let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
            moved_through(&fixture, TASK, &moves).await?;
            let mut live = fixture.hub.workers.live_runs();
            live.wait_for(|live| *live == 0).await?;
            let tree = repo_at(&fixture.main).worktree("abc-0001");
            let commit = git_out(&tree, &["rev-parse", "HEAD"])?;
            let closed = fixture.hub.repos.close(&PROJECT.parse()?).await;
            drop(closed.map_err(|error| error.to_string())?);
            fs::remove_dir_all(&log)?;
            fs::rename(&kept, &log)?;
            fs::create_dir(&kept)?;
            assert_eq!(statuses(&fixture, TASK)?, ["CLAIMED", "RUNNING"]);
            assert_eq!(
                steps(&fixture, &run)?,
                ["dispatched", "reported", "committed"]
            );

            crate::recovery::at_boot(&fixture.hub).await;

            moved_through(&fixture, TASK, &moves).await?;
            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            let gated = fixture.of("batch.step", &run)?;
            let gated = gated.last().ok_or("no step")?;
            assert_eq!(gated["step"], "gated", "{gated}");
            assert_eq!(
                gated["ref"],
                json!({"commit": commit.trim(), "passed": true})
            );
            assert_eq!(fs::read_to_string(&ran)?, "ran\nran\n");
            let report = fixture.of("run.report", &run)?;
            let report = report.last().ok_or("no report")?;
            assert!(report.to_string().contains("listed.txt"), "{report}");
            assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, commit);
            assert_eq!(git_out(&tree, &["rev-parse", "HEAD^"])?, head);
            Ok(())
        }

        /// A file is in the place of the folder the evidence goes into.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn gate_run_with_no_result_fails_the_task_and_says_why() -> TestResult {
            let fixture = with_gates(SUBSCRIPTION, &["false"]).await?;
            let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
            fs::remove_dir(&evidence)?;
            fs::write(&evidence, "")?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            let errors = fixture.of("run.error", &run)?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "gates_not_run");
            let records = fixture.records()?;
            let notices: Vec<&Value> = records
                .iter()
                .filter(|record| record["kind"] == "notice")
                .map(|record| &record["data"])
                .collect();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(notices[0]["code"], "gates_not_run");
            assert_eq!(notices[0]["text"], errors[0]["message"]);
            let text = notices[0]["text"].as_str().ok_or("no text")?;
            assert!(text.contains("have no result recorded on"), "{text}");
            // The gate did fail, and only its evidence could not be kept.
            assert!(!text.contains("no gate failed"), "{text}");
            assert_eq!(
                steps(&fixture, &run)?,
                ["dispatched", "reported", "committed"]
            );
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn gate_repeat_cancel_during_a_gate_ends_the_run_and_records_no_result() -> TestResult
        {
            let fixture = with_gates(SUBSCRIPTION, &["echo x > ../begun; exec sleep 600"]).await?;
            let begun = repo_at(&fixture.main).worktree("begun");
            let run = fixture.run().await?;
            appears(&fixture, &begun).await?;

            fixture
                .control(&run, json!({"control": "cancel"}), "cancel-gate")
                .await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "CANCELLED", "{ended}");
            assert_eq!(
                ended["request"]["idempotency_key"], "cancel-gate",
                "{ended}"
            );
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "PLANNED"]).await?;
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            assert_eq!(
                steps(&fixture, &run)?,
                ["dispatched", "reported", "committed"]
            );
            let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
            assert_eq!(fs::read_dir(evidence)?.count(), 0);
            Ok(())
        }

        /// The strict profile refuses a registry host that the standard one
        /// opens.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn gate_run_serves_the_gates_under_the_profile_of_the_repository() -> TestResult {
            let gate = "echo x > ../begun; while [ -e ../begun ]; do sleep 0.02; done";
            let fixture = with_gates(&strict(), &[gate]).await?;
            let begun = repo_at(&fixture.main).worktree("begun");
            let run = fixture.run().await?;
            appears(&fixture, &begun).await?;

            let socket = fixture.run_home(&run).join("gate-proxy.sock");
            let answer = connect_reply(socket, "index.crates.io").await;

            fs::remove_file(&begun)?;
            let answer = answer?;
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
            fixture.ended(&run).await?;
            let decided = fixture.of("sandbox_decision", &run)?;
            assert_eq!(decided.len(), 1, "{decided:?}");
            assert_eq!(decided[0]["decision"], "deny", "{decided:?}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn plan_a_task_again_whose_queued_or_running_run_is_cancelled() -> TestResult {
            let layer = format!("{SUBSCRIPTION}[hub]\nmax_runs = 1\n");
            let fixture = Fixture::new(scenario("sleep")?, &layer).await?;
            plan(
                &fixture,
                &[
                    planned("ABC-0001", &["src/a"]),
                    planned("ABC-0002", &["src/b"]),
                ],
            )
            .await?;
            let running = fixture.run().await?;
            at_work(&fixture, &running).await?;
            let queued = dispatch_task(&fixture, "ABC-0002", "queued").await?;
            let queued = queued["run"].as_str().ok_or(format!("{queued}"))?;
            assert_eq!(statuses(&fixture, "ABC-0002")?, ["CLAIMED"]);

            for run in [queued, &running] {
                fixture
                    .control(run, json!({"control": "cancel"}), run)
                    .await?;
                assert_eq!(fixture.ended(run).await?["status"], "CANCELLED");
            }

            moved_through(&fixture, "ABC-0002", &["CLAIMED", "PLANNED"]).await?;
            moved_through(&fixture, "ABC-0001", &["CLAIMED", "RUNNING", "PLANNED"]).await?;
            let again = dispatch_task(&fixture, "ABC-0002", "again").await?;
            assert_eq!(again["errors"], Value::Null, "{again}");
            Ok(())
        }

        /// The Run and its Task are in two files, and only the Run's cannot
        /// be written.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn leave_a_task_running_whose_runs_end_was_not_written() -> TestResult {
            let fixture = in_batch(scenario("sleep")?).await?;
            let run = fixture.run().await?;
            at_work(&fixture, &run).await?;
            let log = repo_at(&fixture.main).runtime_path(eawf_layout::RuntimeKind::Log);
            for entry in fs::read_dir(log)? {
                let file = entry?;
                if file.file_name().to_string_lossy().starts_with("run-") {
                    let mut read_only = file.metadata()?.permissions();
                    read_only.set_readonly(true);
                    fs::set_permissions(file.path(), read_only)?;
                }
            }

            fixture
                .control(&run, json!({"control": "cancel"}), "cancel")
                .await?;

            let mut live = fixture.hub.workers.live_runs();
            live.wait_for(|live| *live == 0).await?;
            let moves = fixture.of("run.status", &run)?;
            let last = moves.last().ok_or("the Run has no status")?;
            assert_eq!(last["status"], "RUNNING", "{moves:?}");
            assert_eq!(statuses(&fixture, TASK)?, ["CLAIMED", "RUNNING"]);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_a_task_whose_retry_crashed_too_or_that_has_no_report() -> TestResult {
            for (played, runs) in [("crash", 2), ("no_report", 1)] {
                let fixture = in_batch(scenario(played)?).await?;

                fixture.run().await?;

                moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"])
                    .await
                    .map_err(|error| format!("{played}: {error}"))?;
                let opened = fixture.records()?;
                let opened = opened.iter().filter(|record| record["kind"] == "run.open");
                assert_eq!(opened.count(), runs, "{played}");
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn keep_a_task_running_while_its_crashed_run_is_retried() -> TestResult {
            let root = tempfile::tempdir()?;
            let crashed = root.path().join("crashed");
            let fixture = in_batch(shell_worker(&format!(
                r#"if [ -e '{0}' ]; then exec "$0" sleep; fi; : > '{0}'; exec "$0" crash"#,
                crashed.display()
            ))?)
            .await?;
            let first = fixture.run().await?;
            assert_eq!(fixture.ended(&first).await?["status"], "FAILED");

            at_work(&fixture, "RUN-00000002").await?;

            assert_eq!(statuses(&fixture, TASK)?, ["CLAIMED", "RUNNING"]);
            fixture
                .wait_for("batch.step", "RUN-00000002", |step| {
                    step["step"] == "dispatched"
                })
                .await?;
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_a_task_reported_blocked_and_leave_its_changes_uncommitted() -> TestResult {
            let fixture = in_batch(shell_worker(
                r#"
printf 'listed\n' > listed.txt
"$0" report < /dev/null | sed 's/"changed_paths":\[\]/"changed_paths":["listed.txt"]/; s/"verdict":"pass"/"verdict":"blocked"/'
"#,
            )?)
            .await?;
            let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            assert_eq!(steps(&fixture, &run)?, ["dispatched", "reported"]);
            let tree = repo_at(&fixture.main).worktree("abc-0001");
            assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
            assert!(tree.join("listed.txt").is_file());
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn retry_no_run_from_before_its_task_had_a_batch() -> TestResult {
            let root = tempfile::tempdir()?;
            let go = root.path().join("go");
            let fixture = Fixture::new(
                shell_worker(&format!(
                    r#"until [ -e '{}' ]; do sleep 0.02; done; exec "$0" crash"#,
                    go.display()
                ))?,
                SUBSCRIPTION,
            )
            .await?;
            let run = fixture.run().await?;
            fixture
                .wait_for("run.status", &run, |data| data["status"] == "RUNNING")
                .await?;
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            // Plans are applied under the guard, which is given in the order
            // it was asked for: this gets it between the end and the retry.
            let mut alone = state.mutating().await;
            fs::write(&go, "")?;
            while !fixture
                .of("run.status", &run)?
                .iter()
                .any(|moved| moved["status"] == "FAILED")
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
                drop(alone);
                alone = state.mutating().await;
            }
            promote(&fixture).await?;
            drop(alone);
            let mut live = fixture.hub.workers.live_runs();
            live.wait_for(|live| *live == 0).await?;
            assert!(fixture.of("run.open", RETRY)?.is_empty());
            assert!(fixture.of("run.status", RETRY)?.is_empty());
            let mut notices = fixture.records()?;
            notices.retain(|record| record["kind"] == "notice");
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(notices[0]["data"]["code"], "retry_not_written");
            assert_eq!(notices[0]["data"]["text"], HELD_BY_THE_PLAN);
            assert!(statuses(&fixture, TASK)?.is_empty());
            assert!(!fixture.run_home(&run).exists(), "its home goes");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_a_task_whose_retry_cannot_be_written_and_file_a_notice() -> TestResult {
            let fixture = in_batch(scenario("crash")?).await?;
            // Leaves one Run key, so the retry gets none.
            crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?
                .submit(NewRecord {
                    actor: "hub".to_owned(),
                    body: Body::EntityCreated(EntityCreated {
                        request: RequestStamp::new("domain.run.create", "high", &json!({}))?,
                        entity: EntityRow::Run(RunRecord {
                            key: "RUN-99999998".parse()?,
                            binding: RunBinding::Helper,
                            status: RunStatus::Completed,
                            exit_class: None,
                            salvaged: false,
                            retry_of: None,
                            interrupted_cause: None,
                            worktree_disposition: None,
                        }),
                    }),
                })?
                .await?;

            let run = fixture.run().await?;

            assert_eq!(run, "RUN-99999999");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            let mut live = fixture.hub.workers.live_runs();
            live.wait_for(|live| *live == 0).await?;
            let mut notices = fixture.records()?;
            notices.retain(|record| record["kind"] == "notice");
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(notices[0]["data"]["code"], "retry_not_written");
            let text = notices[0]["data"]["text"].as_str().unwrap_or_default();
            assert!(
                text.starts_with("ABC-0001 was not dispatched again after RUN-99999999 failed: "),
                "{text}"
            );
            assert!(
                text.ends_with(
                    "; ABC-0001 is FAILED, and the fix loop starts another Run of it or asks you"
                ),
                "{text}"
            );
            assert!(!fixture.run_home(&run).exists(), "its home goes");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_a_task_whose_supervisor_panicked() -> TestResult {
            let fixture = Fixture::with(
                shell_worker(
                    r#""$0" no_report < /dev/null 2> /dev/null | head -n 1
printf '{"kind":"guard.judge","id":1,"run":"%s","tool":"Bash","class":"fs.read_path","target_class":"outside","input_digest":"sha256:%064d"}\n' "$EAWF_RUN" 0
exec sleep 45"#,
                )?,
                SUBSCRIPTION,
                |workers| workers.reviewer = Arc::new(Panicking),
            )
            .await?;
            plan(&fixture, &[planned(TASK, &["listed.txt"])]).await?;

            let run = fixture.run().await?;

            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            let errors = fixture.of("run.error", &run)?;
            assert_eq!(errors[0]["code"], "supervisor_failed", "{errors:?}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn journal_one_dispatched_for_a_run_with_a_salvage_turn() -> TestResult {
            let root = tempfile::tempdir()?;
            let launches = root.path().join("launches");
            // The first worker names its session before it hits its cap.
            let fixture = in_batch(capped_first(&launches, ":")?).await?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["salvaged"], true);
            assert_eq!(fs::read_to_string(&launches)?.lines().count(), 2);
            assert_eq!(
                steps(&fixture, &run)?,
                ["dispatched", "reported", "committed", "gated"]
            );
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_a_task_whose_commit_is_refused() -> TestResult {
            let fixture = in_batch(editing_worker()?).await?;
            install_hook(&fixture.main, "#!/bin/sh\nexit 3\n")?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            let errors = fixture.of("run.error", &run)?;
            assert_eq!(errors[0]["code"], "pre_commit_failed", "{errors:?}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn record_the_end_of_what_a_hook_printed_without_a_key() -> TestResult {
            const KEY: &str = "made-up-value-of-a-key";
            let fixture = Fixture::with(editing_worker()?, SUBSCRIPTION, |workers| {
                workers.env.insert("OPENAI_API_KEY".into(), KEY.into());
            })
            .await?;
            plan(&fixture, &[planned(TASK, &["listed.txt"])]).await?;
            let hook = format!(
                "#!/bin/sh\necho first\nfor i in $(seq 400); do echo 'a line of it'; done\necho 'the last has {KEY} in it'\nexit 3\n"
            );
            install_hook(&fixture.main, &hook)?;

            let run = fixture.run().await?;
            fixture.ended(&run).await?;
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;

            let mut errors = fixture.of("run.error", &run)?;
            let refused = errors.pop().ok_or("no error")?;
            assert_eq!(refused["code"], "pre_commit_failed");
            let mut printed = String::new();
            for error in &errors {
                assert_eq!(error["code"], "pre_commit_output");
                assert_eq!(error["class"], "worker");
                printed.push_str(error["message"].as_str().ok_or("no message")?);
            }
            assert!(!printed.contains(KEY), "{printed}");
            assert!(!printed.contains("first"), "{printed}");
            assert!(printed.contains("the last has "), "{printed}");
            assert!((3_000..=4 << 10).contains(&printed.len()), "{printed}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn claims_check_fails_a_task_that_changed_more_than_it_claims() -> TestResult {
            let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
            plan(&fixture, &[planned(TASK, &["listed"])]).await?;
            let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
            let errors = fixture.of("run.error", &run)?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "write_claim_violation");
            assert_eq!(
                errors[0]["message"],
                "write_claim_violation: ABC-0001 changed paths outside its write claims: listed.txt"
            );
            assert_eq!(steps(&fixture, &run)?, ["dispatched", "reported"]);
            let tree = repo_at(&fixture.main).worktree("abc-0001");
            assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
            assert!(tree.join("listed.txt").is_file());
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn claims_check_takes_a_pass_that_changed_nothing_as_committed() -> TestResult {
            let fixture = in_batch(scenario("report")?).await?;
            let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;

            let run = fixture.run().await?;

            assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            let steps = steps_after_report(&fixture, &run)?;
            assert_eq!(steps.len(), 2, "{steps:?}");
            assert_eq!(steps[0]["ref"]["sha"], base.trim());
            assert_eq!(steps[1]["ref"]["commit"], base.trim());
            let moves = ["CLAIMED", "RUNNING", "READY_TO_INTEGRATE"];
            moved_through(&fixture, TASK, &moves).await
        }
    }

    /// The gate jail of a Run on an API key holds no credential and starts
    /// through the relay, and its proxy's socket goes with the handle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_holds_no_credential_and_starts_through_the_relay() -> TestResult {
        let worker = fake_worker()?;
        let fixture = Fixture::with(scenario("report")?, API_KEY, |workers| {
            workers
                .env
                .insert("ANTHROPIC_API_KEY".into(), "dummy".into());
            workers.confinement = Confinement::Jail;
            // Any file stands in for the two programs: no jail starts.
            workers.bwrap.clone_from(&worker);
            workers.relay.clone_from(&worker);
        })
        .await?;
        let gated = Gated::new(&fixture).await?;

        let (gate, proxy) = gated.gate_jail(&fixture)?;

        assert_eq!(gate.jail.credential, super::Credential::None);
        assert_eq!(gate.jail.relay.as_ref(), Some(&worker));
        let dir = &gated.folders.dir;
        let home = dir.join("gate-home");
        assert_eq!(gate.jail.run_home, home);
        assert_eq!(gate.jail.run_tmp, home.join("tmp"));
        assert_eq!(gate.jail.toolchain_cache, home.join("cache"));
        assert!(gate.jail.run_tmp.is_dir() && gate.jail.toolchain_cache.is_dir());
        let socket = dir.join("gate-proxy.sock");
        assert_eq!(gate.jail.proxy_socket, socket);
        let env = gate.jail.env(&gate.hub)?;
        for name in ["ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR"] {
            assert!(!env.contains_key(std::ffi::OsStr::new(name)), "{name}");
        }
        assert!(
            gate.hub
                .contains_key(std::ffi::OsStr::new("ANTHROPIC_API_KEY"))
        );
        assert!(
            !gate
                .jail
                .argv("sh".as_ref(), &[])
                .contains(&dir.join("proxy.sock").into())
        );
        assert!(socket.exists());
        drop(proxy);
        assert!(!socket.exists(), "the socket is gone with the proxy");
        Ok(())
    }

    /// The hook of a Run on an API key waits while the test talks to the
    /// gate's proxy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_holds_no_credential_and_serves_the_gate_proxy() -> TestResult {
        let Launcher::Program(mut worker) = editing_worker()? else {
            return Err("the worker is no program".into());
        };
        // The fake worker names a plan login; this Run is on an API key.
        worker.args[1] = worker.args[1]
            .to_string_lossy()
            .replace("| sed '", r#"| sed 's/"subscription"/"api_key"/;"#)
            .into();
        let layer = format!(
            "{API_KEY}[network.allow]\nrun = [\"run.example\"]\ngate = [\"gate.example\"]\n"
        );
        let fixture = Fixture::with(Launcher::Program(worker), &layer, |workers| {
            workers
                .env
                .insert("ANTHROPIC_API_KEY".into(), "dummy".into());
        })
        .await?;
        let base = fixture.main.parent().ok_or("no parent")?;
        let (environment, finish) = (base.join("hook-env"), base.join("finish"));
        install_hook(
            &fixture.main,
            &format!(
                "#!/bin/sh\nenv > '{0}.part'\nmv '{0}.part' '{0}'\n\
                 until [ -e '{1}' ]; do sleep 0.02; done\n",
                environment.display(),
                finish.display()
            ),
        )?;
        let run = run_in_batch(&fixture, "BAT-0001").await?;
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        while !environment.exists() {
            if tokio::time::Instant::now() > deadline {
                return Err(format!("no hook ran: {:?}", fixture.records()?).into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let home = fixture.run_home(&run);
        let socket = home.join("gate-proxy.sock");
        // The granted host is allowed, whether or not it resolves.
        let granted = connect_reply(socket.clone(), "gate.example").await?;
        // A second name of the socket, which the Run home's removal leaves.
        let kept = base.join("gate-kept.sock");
        fs::hard_link(&socket, &kept)?;
        let refused = connect_reply(socket.clone(), "run.example").await?;
        fs::write(&finish, "")?;

        assert!(!granted.contains("X-Eawf-Denial"), "{granted}");
        assert!(refused.starts_with("HTTP/1.1 403 "), "{refused}");
        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
        assert_eq!(
            steps_after_report(&fixture, &run)?.len(),
            2,
            "the commit is made and its gates ran"
        );
        let row =
            |decision, rule, target| (json!(decision), json!(rule), json!("egress"), json!(target));
        assert_eq!(
            decision_rows(&fixture, &run)?,
            [
                row("allow", "egress.allow_list", "granted"),
                row("deny", "egress.default_deny", "web"),
            ]
        );
        assert!(!socket.exists() && !home.exists(), "gone with the Run home");
        let gone = std::os::unix::net::UnixStream::connect(&kept);
        assert!(
            matches!(&gone, Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused),
            "the gate's proxy still listens: {gone:?}"
        );
        let environment = fs::read_to_string(environment)?;
        for name in ["ANTHROPIC_API_KEY=", "CLAUDE_CONFIG_DIR="] {
            assert!(!environment.contains(name), "{environment}");
        }
        let home = format!("HOME={}\n", home.join("gate-home").display());
        assert!(environment.contains(&home), "{environment}");
        Ok(())
    }

    /// A hook that waits while the gate's proxy refuses it a host whose row
    /// cannot be written, and then exits with `status`.
    ///
    /// Returns the fixture, the head of the main checkout before the Run and
    /// the Run, which ended.
    async fn unrecorded_in_the_hook(
        status: u8,
    ) -> Result<(Fixture, String, String), Box<dyn Error>> {
        let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
        let base = fixture.main.parent().ok_or("no parent")?;
        let (started, finish) = (base.join("hook-started"), base.join("finish"));
        install_hook(
            &fixture.main,
            &format!(
                "#!/bin/sh\n: > '{}'\nuntil [ -e '{}' ]; do sleep 0.02; done\nexit {status}\n",
                started.display(),
                finish.display()
            ),
        )?;
        let head = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        let run = run_in_batch(&fixture, "BAT-0001").await?;
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        while !started.exists() {
            assert!(tokio::time::Instant::now() < deadline, "no hook ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        refuse_unrecorded(&fixture, &run).await?;
        fs::write(&finish, "")?;
        fixture.ended(&run).await?;
        Ok((fixture, head, run))
    }

    /// Asks the gate's proxy of `run` for a host it refuses while the row of
    /// the refusal cannot be written.
    async fn refuse_unrecorded(fixture: &Fixture, run: &str) -> TestResult {
        // A folder in the place of the run log's file, while the one refusal
        // is recorded, refuses its row alone.
        let log = fs::read_dir(repo_at(&fixture.main).runtime_path(RuntimeKind::Log))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("run-"))
            })
            .ok_or("no run log")?;
        let kept = fixture.main.with_file_name("kept.jsonl");
        fs::rename(&log, &kept)?;
        fs::create_dir(&log)?;
        let socket = fixture.run_home(run).join("gate-proxy.sock");
        let refused = connect_reply(socket, "refused.example").await;
        fs::remove_dir(&log)?;
        fs::rename(&kept, &log)?;
        assert!(refused?.starts_with("HTTP/1.1 403 "));
        Ok(())
    }

    /// The gate passes, and a request it made is not on record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_with_a_refusal_that_is_not_recorded_has_no_result() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let base = fixture.main.parent().ok_or("no parent")?;
        let (started, finish) = (base.join("gate-started"), base.join("finish"));
        let script = format!(
            ": > '{}'; until [ -e '{}' ]; do sleep 0.02; done",
            started.display(),
            finish.display()
        );
        let gates: [(&str, &[&str]); 1] = [("waits", &["sh", "-c", &script])];
        let refuse = async {
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            while !started.exists() {
                assert!(tokio::time::Instant::now() < deadline, "no gate ran");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let run = "RUN-00000001";
            // The first row makes the log.
            let socket = fixture.run_home(run).join("gate-proxy.sock");
            connect_reply(socket, "refused.example").await?;
            refuse_unrecorded(&fixture, run).await?;
            Ok::<_, Box<dyn Error>>(fs::write(&finish, "")?)
        };

        let (ran, refused) = tokio::join!(
            run_gates_of(&fixture, &gates, Duration::from_secs(60)),
            refuse
        );

        refused?;
        let error = ran.err().ok_or("the gates have a result")?;
        let error = error.downcast::<super::gates::GateError>()?;
        assert!(
            matches!(*error, super::gates::GateError::Unrecorded(_)),
            "{error}"
        );
        let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
        assert!(!evidence.join("RUN-00000001").exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denial_unrecorded_in_the_hook_ends_the_run_with_no_commit() -> TestResult {
        for (status, codes) in [
            (0, &["denial_unrecorded"][..]),
            (3, &["pre_commit_failed", "denial_unrecorded"][..]),
        ] {
            let (fixture, head, run) = unrecorded_in_the_hook(status).await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "FAILED", "hook exit {status}: {ended}");
            assert_eq!(ended["exit_class"], "no_report", "{ended}");
            let errors = fixture.of("run.error", &run)?;
            let found: Vec<&Value> = errors.iter().map(|error| &error["code"]).collect();
            assert_eq!(found, codes, "{errors:?}");
            assert!(fixture.of("sandbox_decision", &run)?.is_empty());
            let tree = repo_at(&fixture.main).worktree("abc-0001");
            assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, head);
            assert!(steps_after_report(&fixture, &run)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn gate_jail_home_is_made_anew_and_anything_but_a_folder_there_is_refused() -> TestResult {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let root = tempfile::tempdir()?;
        let home = root.path().join("gate-home");
        assert_eq!(fresh_gate_home(root.path())?, home);
        assert_eq!(fs::metadata(&home)?.permissions().mode() & 0o777, 0o700);
        for name in ["tmp", "cache"] {
            assert_eq!(
                fs::metadata(home.join(name))?.permissions().mode() & 0o777,
                0o700
            );
        }
        // What a hub that crashed during a hook leaves, with a link out.
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        fs::write(target.join("kept"), "")?;
        fs::write(home.join("left"), "")?;
        symlink(&target, home.join("link"))?;
        assert_eq!(fresh_gate_home(root.path())?, home);
        assert!(!home.join("left").exists() && fs::symlink_metadata(home.join("link")).is_err());
        assert!(target.join("kept").exists(), "a link is not followed");

        let refused = || {
            matches!(
                fresh_gate_home(root.path()),
                Err(eawf_jail::LaunchError::JailUnavailable { .. })
            )
        };
        fs::remove_dir_all(&home)?;
        symlink(&target, &home)?;
        assert!(refused(), "a link to a folder");
        assert!(target.join("kept").exists());
        fs::remove_file(&home)?;
        fs::write(&home, "")?;
        assert!(refused(), "a file");
        Ok(())
    }

    /// The gate's proxy listens beside the Run's, also where only one of
    /// the two sockets still fits in the Run home, until the Run ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_in_a_deep_hub_home_is_served_on_a_short_socket_until_the_run_ends()
    -> TestResult {
        // The Run home's length: far too long, then too long for the
        // gate's socket alone.
        for length in [200, 90] {
            let fixture = Fixture::with(editing_worker()?, SUBSCRIPTION, |workers| {
                let rest = workers.runs.join("ABC-RUN-00000001");
                let missing = length - 1 - rest.as_os_str().len().min(length - 2);
                workers.runs = workers.runs.join("h".repeat(missing));
            })
            .await?;
            let base = fixture.main.parent().ok_or("no parent")?;
            let (started, finish) = (base.join("hook-runs"), base.join("finish"));
            install_hook(
                &fixture.main,
                &format!(
                    "#!/bin/sh\n: > '{}'\nuntil [ -e '{}' ]; do sleep 0.02; done\n",
                    started.display(),
                    finish.display()
                ),
            )?;
            let run = run_in_batch(&fixture, "BAT-0001").await?;
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            while !started.exists() {
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("no hook ran: {:?}", fixture.records()?).into());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let home = fixture.run_home(&run);
            let gate = super::proxy_socket(&home, super::GATE_PROXY_SOCKET);
            let own = super::proxy_socket(&home, super::PROXY_SOCKET);
            assert!(gate.starts_with("/var/tmp"), "{}", gate.display());
            for socket in [&gate, &own] {
                std::os::unix::net::UnixStream::connect(socket)?;
            }
            fs::write(&finish, "")?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
            assert_eq!(
                steps_after_report(&fixture, &run)?.len(),
                2,
                "it is committed and its gates ran"
            );
            let folder = gate.parent().ok_or("no folder")?;
            assert!(!folder.exists(), "{} stays", folder.display());
            assert!(!home.exists());
        }
        Ok(())
    }

    /// Waits until a process of the fixture's Run made `file`.
    async fn appears(fixture: &Fixture, file: &Path) -> TestResult {
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        while !file.exists() {
            if tokio::time::Instant::now() > deadline {
                let file = file.display();
                return Err(format!("no {file}: {:?}", fixture.records()?).into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Dispatches the fixture's Task, whose hook waits until `marker` is
    /// gone, and cancels the Run once the hook runs. The Run then ends
    /// CANCELLED with no commit, while the marker is still there.
    ///
    /// Returns the Run's key.
    async fn cancel_during_the_hook(
        fixture: &Fixture,
        marker: &Path,
    ) -> Result<String, Box<dyn Error>> {
        let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        install_hook(
            &fixture.main,
            &format!(
                "#!/bin/sh\n: > '{0}'\nwhile [ -e '{0}' ]; do sleep 0.02; done\n",
                marker.display()
            ),
        )?;
        let run = run_in_batch(fixture, "BAT-0001").await?;
        appears(fixture, marker).await?;

        let cancel = fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;

        assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        assert_eq!(ended["exit_class"], "cancelled", "{ended}");
        assert!(marker.exists(), "the hook did not end by itself");
        assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
        assert!(steps_after_report(fixture, &run)?.is_empty());
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
        Ok(run)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_during_the_hook_ends_the_run_cancelled_without_a_commit() -> TestResult {
        let fixture = Fixture::new(editing_worker()?, SUBSCRIPTION).await?;
        let marker = fixture.main.with_file_name("hook-runs");
        // With the jail off the hook's own processes end with the marker,
        // which goes with the fixture.
        cancel_during_the_hook(&fixture, &marker).await?;
        Ok(())
    }

    /// The hook of a cancelled Run goes with its scope.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_ends_with_its_scope_on_a_cancel() -> TestResult {
        let Launcher::Program(mut worker) = editing_worker()? else {
            return Err("the worker is no program".into());
        };
        let profile = fake_worker()?.parent().ok_or("no parent")?.to_path_buf();
        worker.folders = vec![profile.clone()];
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", &profile)?;
        let instance = own_instance()?;
        let fixture = Fixture::with(Launcher::Program(worker), SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
        })
        .await?;
        let marker = repo_at(&fixture.main)
            .worktree("abc-0001")
            .join("hook-runs");

        let run = cancel_during_the_hook(&fixture, &marker).await?;

        scope_ends(&fixture, &run).await
    }

    /// The relay goes while the worker runs, so the worker had its jail and
    /// its work gets none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_without_the_relay_fails_the_task_with_no_commit() -> TestResult {
        let Launcher::Program(mut worker) = editing_worker()? else {
            return Err("the worker is no program".into());
        };
        let mut script: std::ffi::OsString =
            ": > begun; while [ -e begun ]; do sleep 0.02; done\n".into();
        script.push(&worker.args[1]);
        worker.args[1] = script;
        let profile = fake_worker()?.parent().ok_or("no parent")?.to_path_buf();
        worker.folders = vec![profile.clone()];
        let folder = tempfile::tempdir()?;
        let relay = folder.path().join("eawf-jail-relay");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-relay", &profile)?,
            &relay,
        )?;
        let instance = own_instance()?;
        let fixture = Fixture::with(Launcher::Program(worker), SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay.clone_from(&relay);
            use_systemd(workers, instance);
        })
        .await?;
        plan(&fixture, &[planned(TASK, &["listed.txt"])]).await?;
        let base = git_out(&fixture.main, &["rev-parse", "HEAD"])?;
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        let run = fixture.run().await?;
        appears(&fixture, &tree.join("begun")).await?;

        fs::remove_file(&relay)?;
        fs::remove_file(tree.join("begun"))?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        moved_through(&fixture, TASK, &["CLAIMED", "RUNNING", "FAILED"]).await?;
        let errors = fixture.of("run.error", &run)?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "jail_unavailable", "{errors:?}");
        let message = errors[0]["message"].as_str().ok_or("no message")?;
        assert!(message.contains(&relay.display().to_string()), "{message}");
        assert!(steps_after_report(&fixture, &run)?.is_empty());
        assert_eq!(git_out(&tree, &["rev-parse", "HEAD"])?, base);
        Ok(())
    }

    /// A fixture whose hub starts processes in real jails.
    async fn jailed_fixture() -> Result<Fixture, Box<dyn Error>> {
        let profile = fake_worker()?.parent().ok_or("no parent")?.to_path_buf();
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", &profile)?;
        let instance = own_instance()?;
        Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
        })
        .await
    }

    /// Runs `gates`, ids and command lines, as those of the fixture's Task,
    /// each for at most `limit`.
    ///
    /// Returns the ids of the gates that failed and the evidence of each gate.
    async fn run_gates_of(
        fixture: &Fixture,
        gates: &[(&str, &[&str])],
        limit: Duration,
    ) -> Result<(Vec<String>, std::collections::BTreeMap<String, String>), Box<dyn Error>> {
        let mut task = planned(TASK, &["listed.txt"]);
        task["gates"] = gates
            .iter()
            .map(|(id, argv)| json!({"id": id, "argv": argv}))
            .collect();
        plan(fixture, &[task]).await?;
        let gated = Gated::new(fixture).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let head = git_out(&gated.tree.path, &["rev-parse", "HEAD"])?;
        let proof = super::Proof {
            task: gated.start.task.clone(),
            run: gated.start.run.clone(),
            commit: super::ObjectId::try_from(head.trim().to_owned())?,
            tree: gated.tree.clone(),
            settings: super::gate_settings(&gated.start),
            limit,
        };
        let pending = std::future::pending();
        let ran = super::gates::run_gates(&fixture.hub.workers, &state, &proof, pending).await?;
        let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
        let mut texts = std::collections::BTreeMap::new();
        for (id, _) in gates {
            let folder = evidence.join(proof.run.as_str()).join(proof.task.as_str());
            let file = folder.join(format!("{id}.txt"));
            texts.insert((*id).to_owned(), fs::read_to_string(file)?);
        }
        Ok((ran.failed, texts))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_keeps_the_host_from_a_gate() -> TestResult {
        let fixture = jailed_fixture().await?;
        let secret = fixture.main.with_file_name("hub").join("secret");
        fs::write(&secret, "hub-home-text\n")?;
        let planted = fixture.main.join("planted");
        let hook = fixture.main.join(".git").join("hooks").join("planted");
        let read = format!("cat '{}'", secret.display());
        let write = format!("echo x > '{}'", planted.display());
        let plant = format!("echo x > '{}'", hook.display());
        let gates: [(&str, &[&str]); 8] = [
            ("reads", &["sh", "-c", &read]),
            ("writes", &["sh", "-c", &write]),
            ("hooks", &["sh", "-c", &plant]),
            (
                "reaches",
                &["curl", "-sS", "-m", "20", "https://refused.example/"],
            ),
            ("missing", &["no-such-program"]),
            ("works", &["sh", "-c", "test -e .gitignore && echo x > new"]),
            ("next", &["test", "!", "-e", "new"]),
            ("literal", &["echo", "$(id); a | b > c ${HOME} $$"]),
        ];

        let (failed, texts) = run_gates_of(&fixture, &gates, super::GATE_LIMIT).await?;

        let expected = ["reads", "writes", "hooks", "reaches", "missing"];
        assert_eq!(failed, expected, "{texts:?}");
        assert!(!texts["reads"].contains("hub-home-text"));
        for refused in ["writes", "hooks"] {
            let text = &texts[refused];
            assert!(text.contains("Read-only file system"), "{text}");
        }
        assert!(!planted.exists() && !hook.exists());
        assert!(texts["missing"].contains("no-such-program"), "{texts:?}");
        let literal = &texts["literal"];
        assert!(
            literal.ends_with("output:\n$(id); a | b > c ${HOME} $$\n"),
            "{literal}"
        );
        let decided = fixture.of("sandbox_decision", "RUN-00000001")?;
        let refused = decided.iter().filter(|row| row["decision"] == "deny");
        assert_eq!(refused.count(), 1, "{decided:?}");
        Ok(())
    }

    /// The jail of a worker shows the same worktree and git folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_shows_the_copy_of_a_saved_patch_and_not_the_patch() -> TestResult
    {
        let fixture = jailed_fixture().await?;
        let repo = repo_at(&fixture.main);
        let saved = repo
            .runtime(RuntimeKind::Recovery)?
            .join("RUN-00000001.patch");
        let work = "diff --git a/work b/work\nnew file mode 100644\n--- /dev/null\n+++ b/work\n@@ -0,0 +1 @@\n+the work\n";
        fs::write(&saved, work)?;
        let gated = Gated::new(&fixture).await?;
        let offered = crate::recovery::offer_patch(
            &fixture.main,
            &gated.tree.path,
            &gated.start.task,
            std::slice::from_ref(&saved),
        )?;
        let Some(packet::Lost::Saved(copy)) = offered else {
            return Err(format!("no copy was made: {offered:?}").into());
        };
        let (gate, _proxy) = gated.gate_jail(&fixture)?;
        let cat = |file: &Path| {
            let args = [file.as_os_str().to_owned()];
            let mut command = gate.jail.command(&gate.hub, "cat".as_ref(), &args)?;
            Ok::<_, Box<dyn Error>>(command.stdin(std::process::Stdio::null()).output()?)
        };

        let hidden = cat(&saved)?;
        let hidden = String::from_utf8_lossy(&hidden.stderr);
        assert!(hidden.contains("No such file or directory"), "{hidden}");
        let shown = cat(&copy)?;
        assert_eq!(shown.stdout, work.as_bytes(), "{shown:?}");
        Ok(())
    }

    /// `systemd-run` and `bwrap` exit 1, as a gate that failed does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_that_does_not_start_is_no_gate_that_failed() -> TestResult {
        let profile = fake_worker()?.parent().ok_or("no parent")?.to_path_buf();
        for (about, folder, says) in [
            (
                "no tool folder",
                Some(profile.join("no-folder")),
                "no-folder",
            ),
            ("no user bus", None, "bus"),
        ] {
            let Launcher::Program(mut worker) = scenario("report")? else {
                return Err("the worker is no program".into());
            };
            let has_bus = folder.is_some();
            worker.folders.extend(folder);
            let relay = eawf_testkit::binary::sibling("eawf-jail-relay", &profile)?;
            let instance = own_instance()?;
            let fixture = Fixture::with(Launcher::Program(worker), SUBSCRIPTION, |workers| {
                workers.confinement = Confinement::Jail;
                workers.relay = relay;
                if has_bus {
                    use_systemd(workers, instance);
                } else {
                    workers.instance = instance;
                    let nowhere = workers.runs.join("nowhere").into_os_string();
                    workers.env.insert("XDG_RUNTIME_DIR".into(), nowhere);
                }
            })
            .await?;

            let ran = run_gates_of(&fixture, &[("ok", &["true"])], super::GATE_LIMIT).await;

            let error = ran.err().ok_or("the gates have a result")?;
            let error = error.downcast::<super::gates::GateError>()?;
            let text = error.to_string();
            assert!(
                matches!(*error, super::gates::GateError::Jail(_)),
                "{about}: {text}"
            );
            assert!(text.contains(says), "{about}: {text}");
            let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
            assert!(!evidence.join("RUN-00000001").exists(), "{about}");
        }
        Ok(())
    }

    /// A folder the jail needs goes while the first gate runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_that_stops_between_gates_is_no_gate_that_failed() -> TestResult {
        let profile = fake_worker()?.parent().ok_or("no parent")?.to_path_buf();
        let tools = tempfile::tempdir()?;
        let folder = tools.path().join("tool-folder");
        fs::create_dir(&folder)?;
        let Launcher::Program(mut worker) = scenario("report")? else {
            return Err("the worker is no program".into());
        };
        worker.folders.push(folder.clone());
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", &profile)?;
        let instance = own_instance()?;
        let fixture = Fixture::with(Launcher::Program(worker), SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
        })
        .await?;
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        let waits = ": > begun; until [ -e finish ]; do sleep 0.02; done";
        let gates: [(&str, &[&str]); 2] = [("first", &["sh", "-c", waits]), ("second", &["true"])];
        let removes = async {
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            while !tree.join("begun").exists() {
                assert!(tokio::time::Instant::now() < deadline, "no gate ran");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            fs::remove_dir(&folder)?;
            fs::write(tree.join("finish"), "")
        };

        let (ran, removed) = tokio::join!(
            run_gates_of(&fixture, &gates, Duration::from_secs(60)),
            removes
        );

        removed?;
        let error = ran.err().ok_or("the gates have a result")?;
        let error = error.downcast::<super::gates::GateError>()?;
        let text = error.to_string();
        assert!(matches!(*error, super::gates::GateError::Jail(_)), "{text}");
        assert!(text.contains("tool-folder"), "{text}");
        let evidence = repo_at(&fixture.main).local(eawf_layout::LocalKind::Evidence)?;
        assert!(!evidence.join("RUN-00000001").exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_repeat_under_bwrap_ends_a_hanging_gate_with_its_children() -> TestResult {
        let fixture = jailed_fixture().await?;
        // The child has a session of its own, so no signal to the gate's
        // process group ends it.
        let script = "echo begun; setsid sh -c 'echo child; exec sleep 600' & wait";
        let gates: [(&str, &[&str]); 1] = [("hangs", &["sh", "-c", script])];

        let (failed, texts) = run_gates_of(&fixture, &gates, Duration::from_secs(3)).await?;

        assert_eq!(failed, ["hangs"]);
        let text = &texts["hangs"];
        assert!(text.contains("\nresult: timed out after 3 s\n"), "{text}");
        assert!(text.contains("child\n"), "no child ran: {text}");
        scope_ends(&fixture, "RUN-00000001").await
    }

    /// Waits until no scope of `run` is left, and with it no process.
    async fn scope_ends(fixture: &Fixture, run: &str) -> TestResult {
        let instance = &fixture.hub.workers.instance;
        let pattern = eawf_jail::scope_pattern(instance, &fixture.project, &run.parse()?);
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        loop {
            let listed = eawf_layout::process::command("systemctl")
                .args(["--user", "list-units", "--no-legend", "--plain", &pattern])
                .stdin(Stdio::null())
                .output()?;
            assert!(listed.status.success(), "{listed:?}");
            if listed.stdout.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline {
                return Err(String::from_utf8_lossy(&listed.stdout).into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// An instance of this process's own: a recovery test of any run on this
    /// host stops the scopes of the Runs of the fixture's instance.
    fn own_instance() -> Result<Instance, Box<dyn Error>> {
        Ok(Instance::parse(&format!("gate-{}", std::process::id()))?)
    }

    /// Lets `workers` start scopes of `instance` in the user's systemd
    /// manager.
    fn use_systemd(workers: &mut Workers, instance: Instance) {
        workers.instance = instance;
        workers.env.extend(
            ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"]
                .into_iter()
                .filter_map(|name| Some((name.into(), std::env::var_os(name)?))),
        );
    }

    /// The worker plants files in its home and at the gate's paths; then
    /// the hook of its commit writes what it finds beside the log of the
    /// worktree's HEAD, where setting the worktree back for the Task's gate
    /// leaves it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_hides_the_credential_and_the_run_proxy() -> TestResult {
        let Launcher::Program(mut worker) = editing_worker()? else {
            return Err("the worker is no program".into());
        };
        let fake = fake_worker()?;
        let profile = fake.parent().ok_or("no parent")?;
        worker.folders = vec![profile.to_path_buf()];
        let plant = r#"
echo planted > "$HOME/planted"
echo planted > /tmp/planted-tmp
mkdir -p "$CARGO_HOME" && echo planted > "$CARGO_HOME/planted-cache"
seen=$(git rev-parse --absolute-git-dir)/logs
[ -e "$CARGO_HOME/planted-cache" ] && echo yes > "$seen/worker-planted-cache"
git config --file "$HOME/.gitconfig" planted.key value
[ "$CLAUDE_CODE_OAUTH_TOKEN" = made-up-token ] && echo yes > "$seen/worker-saw-credential"
[ -e "$HOME/.claude" ] && echo yes > "$seen/worker-saw-login"
"#;
        let edit = worker.args[1].to_string_lossy().into_owned();
        worker.args[1] = format!("{plant}{edit}").into();
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", profile)?;
        let layer = format!("{SUBSCRIPTION}[network.allow]\ngate = [\"gate.example\"]\n");
        let instance = own_instance()?;
        let fixture = Fixture::with(Launcher::Program(worker), &layer, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
            fs::create_dir_all(workers.operator_home.join(".claude")).unwrap();
            workers
                .env
                .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "dummy".into());
        })
        .await?;
        let dir = fixture.run_home("RUN-00000001");
        install_hook(
            &fixture.main,
            &format!(
                r#"#!/bin/sh
{{
    ls -A "$HOME" /tmp "$CARGO_HOME" "$CARGO_HOME/.."
    env | sed 's/^/env /'
    git config --global --list
    curl -s -m 5 --unix-socket '{0}/proxy.sock' http://run.example/
    echo "run-proxy $?"
    curl -s -m 5 --unix-socket '{0}/gate-proxy.sock' http://run.example/ > /dev/null
    echo "gate-proxy $?"
    curl -s -m 20 -x "$HTTPS_PROXY" https://gate.example/
}} > "$(git rev-parse --absolute-git-dir)/logs/hook-saw" 2>&1
exit 0
"#,
                dir.display()
            ),
        )?;
        let run = run_in_batch(&fixture, "BAT-0001").await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(fixture.of("run.error", &run)?, Vec::<Value>::new());
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        let tree = PathBuf::from(git_out(&tree, &["rev-parse", "--absolute-git-dir"])?.trim());
        let tree = tree.join("logs");
        assert!(
            tree.join("worker-saw-credential").exists(),
            "the worker's jail holds the saved token"
        );
        assert!(!tree.join("worker-saw-login").exists());
        assert!(tree.join("worker-planted-cache").exists());
        let saw = fs::read_to_string(tree.join("hook-saw"))?;
        for hidden in [
            "planted",
            "made-up-token",
            "env CLAUDE",
            "env ANTHROPIC_",
            "env OPENAI_",
        ] {
            assert!(!saw.contains(hidden), "{hidden}: {saw}");
        }
        assert!(saw.contains("user.name=eawf fixture"), "{saw}");
        // curl exits 7 when it cannot connect.
        assert!(saw.contains("run-proxy 7\n"), "{saw}");
        assert!(
            saw.contains("gate-proxy ") && !saw.contains("gate-proxy 7\n"),
            "{saw}"
        );
        let rows = decision_rows(&fixture, &run)?;
        let allowed: Vec<_> = rows.iter().filter(|row| row.0 == "allow").collect();
        assert_eq!(
            allowed,
            [&(
                json!("allow"),
                json!("egress.allow_list"),
                json!("egress"),
                json!("granted")
            )],
            "{rows:?}"
        );
        Ok(())
    }

    /// The report schema `claude -p` is given holds `$` signs that
    /// `systemd-run` leaves alone, so a systemd that does not know the option
    /// against its expansion still starts such a worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claude_report_schema_starts_in_the_jail_without_the_expansion_option() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let gated = Gated::new(&fixture).await?;
        let jail = run_jail(
            &fixture.hub.workers,
            &fixture.main,
            &gated.folders,
            &gated.writable,
            (&fixture.project, &gated.start),
            &gated.start.program,
            None,
        );
        let schema = crate::worker::report_schema::claude().to_string();
        assert!(schema.contains('$'), "{schema}");
        let argv = jail.argv("claude".as_ref(), &["--json-schema".into(), schema.into()]);
        let option = argv
            .iter()
            .find(|arg| arg.to_string_lossy().starts_with("--expand-environment"));
        assert_eq!(option, None);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_jail_of_a_reviewer_run_opens_the_worktree_for_reading() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let mut gated = Gated::new(&fixture).await?;
        for (activity, reads_only) in [
            (super::Activity::Review, true),
            (super::Activity::Implement, false),
        ] {
            gated.start.activity = activity;
            let jail = run_jail(
                &fixture.hub.workers,
                &fixture.main,
                &gated.folders,
                &gated.writable,
                (&fixture.project, &gated.start),
                &gated.start.program,
                None,
            );
            assert_eq!(
                matches!(
                    jail.workspace,
                    eawf_jail::Workspace::ReadOnlyWorktree { .. }
                ),
                reads_only,
                "{activity:?}: {:?}",
                jail.workspace
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_verdict_comes_from_a_jail_that_only_reads_the_audited_worktree() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let mut gated = Gated::new(&fixture).await?;
        let path = repo_at(&fixture.main).worktree("audit-bat-0001");
        let branch = format!(".git/refs/heads/{MILESTONE_BRANCH}");
        let head = fs::read_to_string(fixture.main.join(branch))?;
        let tree =
            eawf_git::worktree::make_audit(&fixture.main, &path, MILESTONE_BRANCH, head.trim())?;
        gated.start.activity = super::Activity::Review;
        let jail = run_jail(
            &fixture.hub.workers,
            &fixture.main,
            &gated.folders,
            &Writable::of(&gated.folders, &tree)?,
            (&fixture.project, &gated.start),
            &gated.start.program,
            None,
        );
        assert!(
            matches!(
                &jail.workspace,
                eawf_jail::Workspace::ReadOnlyWorktree { path: read, .. } if *read == path
            ),
            "{:?}",
            jail.workspace
        );
        Ok(())
    }

    /// A Batch with the one landed Task ABC-0002, whose gate writes in the
    /// worktree as a build does, audited by a worker in the jail that calls its criterion met only when it read the file of the
    /// commit and could write neither to the worktree nor to its git folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn audit_verdict_of_an_auditor_under_bwrap_that_cannot_write_the_worktree() -> TestResult
    {
        use eawf_store::record;

        let fake = fake_worker()?;
        let profile = fake.parent().ok_or("no parent")?;
        let Launcher::Program(mut worker) = shell_worker(
            r#"
outcome=unmet
if [ -s .gitignore ] && ! echo planted > planted && ! echo planted >> .gitignore \
  && ! echo planted > "$(git rev-parse --git-dir)/planted"; then outcome=met; fi
"$0" report | sed "s|\"summary\":\"[^\"]*\"|\"summary\":\"{\\\\\"criteria\\\\\":[{\\\\\"task\\\\\":\\\\\"ABC-0002\\\\\",\\\\\"criterion\\\\\":\\\\\"c1\\\\\",\\\\\"outcome\\\\\":\\\\\"$outcome\\\\\",\\\\\"evidence\\\\\":null}],\\\\\"findings\\\\\":[]}\"|g"
"#,
        )?
        else {
            return Err("the worker is no program".into());
        };
        worker.folders = vec![profile.to_path_buf()];
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", profile)?;
        let instance = own_instance()?;
        let layer = format!(
            "{SUBSCRIPTION}[routing.routes]\n\
             \"review/auditor\" = {{ provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\" }}\n"
        );
        let fixture = Fixture::with(Launcher::Program(worker), &layer, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
        })
        .await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let branch = format!(".git/refs/heads/{MILESTONE_BRANCH}");
        let head = fs::read_to_string(fixture.main.join(branch))?;
        let head = head.trim();
        let digest = format!("sha256:{}", "0".repeat(64));
        for body in [
            record::Body::PlanApplied(serde_json::from_value(json!({
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": MILESTONE_BRANCH, "base": head,
                },
                "batches": [
                    {"key": "BAT-0001", "milestone": "MLS-0001", "status": "ACTIVE", "title": "b"},
                ],
                "tasks": [{
                    "key": "ABC-0002", "title": "t", "kind": "feature", "origin": null,
                    "intent": "i", "write_claims": [], "batch": "BAT-0001",
                    "gates": [{"id": "G-01", "argv": ["sh", "-c", "echo built > built"]}],
                    "criteria": [{"id": "c1", "text": "it works", "gate_ids": ["G-01"]}],
                    "status": "COMPLETED",
                }],
                "cancelled": [],
            }))?),
            record::Body::EntityCreated(serde_json::from_value(json!({
                "request": {
                    "operation": "runtime.task.dispatch", "idempotency_key": "work",
                    "digest": digest,
                },
                "entity": {"kind": "run", "row": {
                    "key": "RUN-00000001", "task_key": "ABC-0002", "job_key": null,
                    "status": "COMPLETED", "exit_class": null, "salvaged": false,
                    "retry_of": null, "interrupted_cause": null, "worktree_disposition": null,
                }},
            }))?),
            record::Body::BatchStep(serde_json::from_value(json!({
                "batch": "BAT-0001", "task": "ABC-0002", "run": "RUN-00000001",
                "step": "landed",
                "ref": {"sha": head, "source": head, "onto": head}, "at": "2026-01-01T00:00:01.000Z",
            }))?),
        ] {
            let actor = "hub".to_owned();
            state.submit(NewRecord { actor, body })?.await?;
        }

        let audited = crate::scheduler::audit::audit(
            &fixture.hub,
            &state,
            &"BAT-0001".parse()?,
            std::num::NonZeroU32::MIN,
            &head.to_owned().try_into()?,
        )
        .await?;

        assert_eq!(audited.verdict, record::Verdict::Pass, "{audited:?}");
        Ok(())
    }

    /// The reviewer allows the call only when it reads the author's file and
    /// can write neither to the worktree nor to its git folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn a_reviewer_run_under_bwrap_reads_the_worktree_and_cannot_write_there() -> TestResult {
        let fake = fake_worker()?;
        let profile = fake.parent().ok_or("no parent")?;
        let Launcher::Program(mut worker) = shell_worker(
            r#"
if [ "$EAWF_RUN" != RUN-00000001 ]; then
  verdict=deny
  if [ "$(cat draft)" = work ] && ! echo planted > planted \
    && ! echo planted > "$(git rev-parse --git-dir)/planted"; then verdict=allow; fi
  "$0" report | sed "s|\"summary\":\"[^\"]*\"|\"summary\":\"{\\\\\"verdict\\\\\":\\\\\"$verdict\\\\\",\\\\\"scope\\\\\":\\\\\"run\\\\\",\\\\\"reason\\\\\":\\\\\"r\\\\\"}\"|g"
  exit
fi
exec 3<&0
echo work > draft
"$0" report < /dev/null | {
  IFS= read -r hello
  printf '%s\n' "$hello"
  printf '{"kind":"guard.judge","id":1,"run":"%s","tool":"Read","class":"fs.read_path","target_class":"outside","input_digest":"sha256:%064d"}\n' "$EAWF_RUN" 0
  IFS= read -r line <&3
  IFS= read -r line <&3
  cat
}"#,
        )?
        else {
            return Err("the worker is no program".into());
        };
        worker.folders = vec![profile.to_path_buf()];
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", profile)?;
        let instance = own_instance()?;
        let fixture = Fixture::with(Launcher::Program(worker), SUBSCRIPTION, |workers| {
            workers.confinement = Confinement::Jail;
            workers.relay = relay;
            use_systemd(workers, instance);
        })
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let rows = fixture.of("sandbox_decision", &run)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["decision"], "allow", "{rows:?}");
        assert_eq!(rows[0]["decided_by"], "reviewer:RUN-00000002", "{rows:?}");
        let tree = repo_at(&fixture.main).worktree("abc-0001");
        assert_eq!(fs::read_to_string(tree.join("draft"))?, "work\n");
        assert!(!tree.join("planted").exists());
        Ok(())
    }

    /// The Run's own jail shows neither the gate's home nor its socket: a
    /// worker reads, changes and creates nothing there, while the same
    /// script with the jail off does all three.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_keeps_its_home_and_socket_from_the_worker() -> TestResult {
        let instance = own_instance()?;
        let fixture = Fixture::with(scenario("report")?, SUBSCRIPTION, |workers| {
            use_systemd(workers, instance);
        })
        .await?;
        let gated = Gated::new(&fixture).await?;
        let dir = &gated.folders.dir;
        let home = fresh_gate_home(dir)?;
        fs::write(home.join("kept"), "gate secret\n")?;
        // The jail binds the Run's socket, so a file holds its place.
        fs::write(dir.join("proxy.sock"), "")?;
        let script = format!(
            "cat '{0}/gate-home/kept'\nmkdir -p '{0}/gate-home'\n\
             echo new > '{0}/gate-home/new'\necho new > '{0}/gate-proxy.sock'\ntrue\n",
            dir.display()
        );
        let read = |confinement| -> Result<String, Box<dyn Error>> {
            let jail = run_jail(
                &fixture.hub.workers,
                &fixture.main,
                &gated.folders,
                &gated.writable,
                (&fixture.project, &gated.start),
                &gated.start.program,
                None,
            );
            let mut child = eawf_jail::launch(
                &jail,
                &fixture.hub.workers.env,
                "sh".as_ref(),
                &["-c".into(), script.clone().into()],
                confinement,
            )?;
            drop(child.stdin.take());
            let output = child.wait_with_output()?;
            assert!(output.status.success(), "{:?}", output.status);
            Ok(String::from_utf8(output.stdout)?)
        };

        assert_eq!(read(Confinement::Jail)?, "");
        assert!(!home.join("new").exists() && !dir.join("gate-proxy.sock").exists());

        assert_eq!(read(Confinement::Off)?, "gate secret\n");
        assert!(home.join("new").exists() && dir.join("gate-proxy.sock").exists());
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
    async fn origin_hosts_name_the_url_and_every_pushurl_of_origin() -> TestResult {
        let hosts = ["fetch.example", "push-a.example", "push-b.example"];
        // The hosts of origin are refused even where a grant names them.
        let layer = format!("{SUBSCRIPTION}[network.allow]\nrun = [\"*.example\"]\n");
        let (fixture, run, socket) = sleeping_run(&layer, |main| {
            let url = |host: &str| format!("https://{host}/a.git");
            git(main, &["remote", "add", "origin", &url(hosts[0])])?;
            for host in &hosts[1..] {
                git(
                    main,
                    &["config", "--add", "remote.origin.pushurl", &url(host)],
                )?;
            }
            git(main, &["remote", "add", "upstream", &url("up.example")])
        })
        .await?;

        for host in hosts {
            let reply = connect_reply(socket.clone(), host).await?;
            assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
            let denial = format!("\r\nX-Eawf-Denial: egress.git_remote host={host}\r\n");
            assert!(reply.contains(&denial), "{reply}");
        }
        let reply = connect_reply(socket, "up.example").await?;
        assert!(!reply.contains("X-Eawf-Denial"), "{reply}");
        fixture
            .control(&run, json!({"control": "cancel"}), "cancel")
            .await?;
        fixture.ended(&run).await?;
        Ok(())
    }

    /// Names the folder of the stub git to the copy of a test that runs with
    /// it on its `PATH`.
    const STUB_GIT: &str = "EAWF_TEST_STUB_GIT";

    #[tokio::test]
    async fn dispatch_reads_origin_off_the_runtime() -> TestResult {
        let Some(stub) = std::env::var_os(STUB_GIT).map(PathBuf::from) else {
            return with_waiting_git(
                "worker::supervise::tests::dispatch_reads_origin_off_the_runtime",
            );
        };
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;

        // git waits for the ping's answer, so a dispatch that reads origin on
        // the runtime's one thread gets the answer only after git gave up.
        let (dispatched, pinged) = tokio::join!(fixture.dispatch("dispatch"), async {
            while !stub.join("waits").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let call = Call {
                hub: Arc::clone(&fixture.hub),
                params: json!({}),
            };
            let answer = fixture.hub.dispatch.call("daemon.ping", call).await;
            let in_time = !stub.join("gave-up").exists();
            fs::write(stub.join("go"), "")?;
            Ok::<_, Box<dyn Error>>((answer?, in_time))
        });

        let (answer, in_time) = pinged?;
        assert!(answer.is_object(), "{answer}");
        assert!(in_time, "the ping waited for git");
        let dispatched = dispatched?;
        assert_eq!(dispatched["run"], "RUN-00000001", "{dispatched}");
        Ok(())
    }

    /// As Go's module cache is, which a hook or a worker may fill.
    #[test]
    fn a_folder_with_read_only_folders_is_removed_and_no_link_is_followed() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let base = tempfile::tempdir()?;
        let outside = base.path().join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("kept"), "")?;
        let home = base.path().join("home");
        let inner = home.join("a").join("b");
        fs::create_dir_all(&inner)?;
        fs::write(inner.join("file"), "")?;
        std::os::unix::fs::symlink(&outside, inner.join("link"))?;
        for folder in [&inner, &home.join("a"), &outside] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500))?;
        }

        let removed = super::remove_folder(&home);

        let mode = fs::metadata(&outside)?.permissions().mode() & 0o777;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700))?;
        removed?;
        assert!(!home.exists());
        assert_eq!(mode, 0o500, "the folder a link names was changed");
        assert!(outside.join("kept").exists());
        let link = base.path().join("moved");
        std::os::unix::fs::symlink(base.path(), &link)?;
        fs::create_dir(&home)?;
        super::remove_folder(&link.join("home"))?;
        assert!(!home.exists(), "kept behind a link of the operator's");
        let missing = super::remove_folder(&home).map_err(|error| error.kind());
        assert_eq!(missing, Err(std::io::ErrorKind::NotFound));
        Ok(())
    }

    /// Were a folder changed by its path, one of the many swaps would lead
    /// the change to the folder outside.
    #[test]
    fn a_folder_swapped_for_a_link_leads_no_change_of_mode_outside() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::atomic::{AtomicBool, Ordering};

        let base = tempfile::tempdir()?;
        let outside = base.path().join("outside");
        fs::create_dir(&outside)?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500))?;
        let home = base.path().join("home");
        let (inner, aside) = (home.join("inner"), base.path().join("aside"));
        let done = Arc::new(AtomicBool::new(false));
        let swapping = {
            let (done, inner) = (Arc::clone(&done), inner.clone());
            let (outside, aside) = (outside.clone(), aside.clone());
            std::thread::spawn(move || {
                // Each step may find that the removal was faster.
                while !done.load(Ordering::Relaxed) {
                    let _ = fs::rename(&inner, &aside);
                    let _ = std::os::unix::fs::symlink(&outside, &inner);
                    let _ = fs::remove_file(&inner);
                    let _ = fs::rename(&aside, &inner);
                }
            })
        };

        let mut changed = false;
        for _ in 0..20_000 {
            // A folder that is not writable has its mode changed.
            let shut = home.join("shut");
            let _ = fs::create_dir_all(&shut);
            let _ = fs::create_dir(&inner);
            let _ = fs::write(shut.join("file"), "");
            let _ = fs::set_permissions(&shut, fs::Permissions::from_mode(0o500));
            let _ = super::remove_folder(&home);
            changed |= fs::metadata(&outside)?.permissions().mode() & 0o777 != 0o500;
        }
        done.store(true, Ordering::Relaxed);
        swapping.join().map_err(|_| "the swaps panicked")?;

        assert!(!changed, "the folder outside was opened to its owner");
        Ok(())
    }

    /// Runs the test `name` again in a process whose `PATH` leads to a git
    /// that makes the file `waits` when it is asked for a remote's URL, then
    /// waits for the file `go`, at most 10 s, after which it makes the file
    /// `gave-up`. The folder of the files is named in [`STUB_GIT`].
    fn with_waiting_git(name: &str) -> TestResult {
        let stub = tempfile::tempdir()?;
        let path = std::env::var_os("PATH").ok_or("no PATH")?;
        let real = std::env::split_paths(&path)
            .map(|folder| folder.join("git"))
            .find(|git| git.is_file())
            .ok_or("no git on PATH")?;
        let git = stub.path().join("git");
        fs::write(
            &git,
            format!(
                r#"#!/bin/sh
case "$*" in *"remote get-url"*)
  stub='{stub}'
  : > "$stub/waits"
  i=0
  while [ ! -e "$stub/go" ]; do
    i=$((i + 1))
    if [ $i -gt 200 ]; then : > "$stub/gave-up"; break; fi
    sleep 0.05
  done ;;
esac
exec '{real}' "$@"
"#,
                stub = stub.path().display(),
                real = real.display(),
            ),
        )?;
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&git, mode)?;
        let folders =
            std::iter::once(stub.path().to_path_buf()).chain(std::env::split_paths(&path));
        let output = eawf_layout::process::command(std::env::current_exe()?)
            .args([name, "--exact", "--nocapture", "--test-threads", "1"])
            .env("PATH", std::env::join_paths(folders)?)
            .env(STUB_GIT, stub.path())
            .stdin(Stdio::null())
            .output()?;
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_whose_origin_git_cannot_read_is_refused_with_gits_text() -> TestResult {
        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let config = fixture.main.join(".git").join("config");
        let sound = fs::read_to_string(&config)?;
        // A `url` without a value fails the read of origin alone.
        fs::write(&config, format!("{sound}[remote \"origin\"]\n\turl\n"))?;

        let refused = fixture.dispatch("dispatch").await;

        let error = refused.err().ok_or("the dispatch started a Run")?;
        let error = error.to_string();
        assert!(error.contains("the origin of the repository"), "{error}");
        assert!(error.contains("remote.origin.url"), "{error}");
        assert!(!fixture.records()?.iter().any(|record| {
            record["kind"] == "run.open" || record["data"].to_string().contains("RUN-")
        }));

        fs::write(&config, sound)?;
        assert_eq!(fixture.dispatch("again").await?["run"], "RUN-00000001");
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

#[cfg(all(test, windows))]
mod windows_tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    use eawf_config::model::Provider;
    use eawf_jail::activity::Activity;
    use eawf_jail::credential::Credential;
    use eawf_jail::env::HubEnv;
    use eawf_jail::policy::Profile;
    use eawf_layout::{Class, Env, Instance, Repo, System, User};
    use eawf_model::keys::RunKey;
    use eawf_store::record::LoginAuth;

    use super::{RunFolders, Start, WorkerProgram, Workers, Writable, resolved, run_container};
    use crate::jail::egress::Egress;
    use crate::registry::Identity;
    use crate::route::Launch;

    /// Writes an empty file at `path`, with its folders.
    fn file(path: &Path) -> std::io::Result<()> {
        fs::create_dir_all(path.parent().unwrap_or(path))?;
        fs::write(path, "")
    }

    fn text(path: &Path) -> String {
        path.display().to_string()
    }

    #[test]
    fn run_container_renders_the_run_folders_tools_and_proxy_port() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = resolved(root.path());
        let (node, git) = (base.join("nodejs"), base.join("Git"));
        file(&node.join("node.exe"))?;
        file(&git.join(r"cmd\git.exe"))?;
        let (sdk, bundle) = (base.join(r"sdk\1.0.0"), base.join("worker"));
        fs::create_dir_all(&sdk)?;
        fs::create_dir_all(&bundle)?;
        let main = base.join("ABC");
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        let tree = eawf_git::worktree::TaskWorktree {
            path: repo.worktree("abc-0001"),
            branch: "feature/abc-0001".to_owned(),
            git_dir: main.join(r".git\worktrees\abc-0001"),
        };
        fs::create_dir_all(&tree.path)?;
        fs::create_dir_all(&tree.git_dir)?;
        let operator = base.join("operator");
        let login = operator.join(r".codex\auth.json");
        file(&login)?;

        let identity = Identity::running(Instance::parse("test-container")?, base.join("hub"));
        let user = User {
            system: System::host(),
            env: [("APPDATA", operator.join(r"AppData\Roaming"))]
                .into_iter()
                .collect::<Env>(),
            home: operator.clone(),
        };
        let mut env: HubEnv = std::env::vars_os()
            .filter(|(name, _)| name.eq_ignore_ascii_case("SYSTEMROOT"))
            .collect();
        env.insert(
            "Path".into(),
            std::env::join_paths([&node, &git.join("cmd")])?,
        );
        let workers = Workers::new(&identity, &user, env);
        fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
        let run: RunKey = "RUN-00000001".parse()?;
        let folders = RunFolders::create(&workers.runs, &"ABC".parse()?, &run)?;
        let program = WorkerProgram {
            program: node.join("node.exe").into_os_string(),
            args: vec![bundle.join("worker.mjs").into_os_string()],
            folders: vec![node.clone(), bundle.clone(), sdk.clone()],
            contract: None,
        };
        let credential = Credential::Codex {
            file: login.clone(),
        };
        let mut start = Start {
            run,
            task: "ABC-0001".parse()?,
            batch: None,
            title: "Do the work".to_owned(),
            route: Launch {
                provider: Provider::Claude,
                model: "claude-sonnet-5".to_owned(),
                effort: "high".to_owned(),
                effort_requested: "high".to_owned(),
                max_turns: None,
                fallback: None,
            },
            selector: "default".to_owned().try_into()?,
            driver: Some(eawf_store::record::Driver::Sdk),
            auth: LoginAuth::Subscription,
            activity: Activity::Implement,
            profile: Profile::Standard,
            egress: Egress {
                gate_granted: Vec::new(),
                git_remote: Vec::new(),
                granted: Vec::new(),
            },
            program: program.clone(),
            prompt: "The work.".to_owned(),
            token_cap: None,
            resume: None,
            limited: false,
            opened: None,
            retry_of: None,
            gone: true,
            review: None,
        };

        let writable = Writable::of(&folders, &tree)?;
        let run = (&start, &credential);
        let request = run_container(&workers, &main, &writable, run, &program, 49_152)?
            .request(&workers.env, eawf_jail::windows::request::entries)?;

        assert_eq!(request.process.cwd, text(&tree.path));
        let run_dir = base.join(r"hub\runs\ABC-RUN-00000001");
        let filesystem = &request.filesystem;
        let state_folder = tree.path.ancestors().nth(2).ok_or("no state folder")?;
        assert_eq!(
            filesystem.readwrite_paths,
            [
                text(&tree.path),
                text(&tree.git_dir),
                text(&run_dir.join("home")),
                text(&run_dir.join("tmp")),
                text(&run_dir.join("cache")),
            ]
        );
        let main_git = main.join(".git");
        for folder in [&node, &git.join("cmd"), &sdk, &bundle, &main_git, &login] {
            assert!(
                filesystem.readonly_paths.contains(&text(folder)),
                "{}: {filesystem:?}",
                folder.display()
            );
        }
        for folder in [
            operator.join(r"AppData\Roaming\eawf"),
            operator.join(".ssh"),
        ] {
            assert!(
                filesystem.denied_paths.contains(&text(&folder)),
                "{}: {filesystem:?}",
                folder.display()
            );
        }
        // Neither is named, as the Run's own folders lie in them; nothing
        // granted opens them.
        for folder in [base.join("hub"), state_folder.to_path_buf()] {
            assert!(
                !filesystem.denied_paths.contains(&text(&folder)),
                "{}: {filesystem:?}",
                folder.display()
            );
            for granted in filesystem
                .readwrite_paths
                .iter()
                .chain(&filesystem.readonly_paths)
            {
                assert!(
                    !eawf_jail::windows::request::holds(Path::new(granted), &folder),
                    "{granted} opens {}",
                    folder.display()
                );
            }
        }
        assert_eq!(
            request.network.runtime_config.network_proxy,
            "http://127.0.0.1:49152"
        );
        for folder in [r"home\AppData\Roaming", r"home\AppData\Local"] {
            assert!(run_dir.join(folder).is_dir(), "{folder}");
        }

        start.activity = Activity::Review;
        let run = (&start, &credential);
        let request = run_container(&workers, &main, &writable, run, &program, 49_152)?
            .request(&workers.env, eawf_jail::windows::request::entries)?;
        for folder in [&tree.path, &tree.git_dir] {
            assert!(!request.filesystem.readwrite_paths.contains(&text(folder)));
            assert!(request.filesystem.readonly_paths.contains(&text(folder)));
        }

        fs::remove_file(git.join(r"cmd\git.exe"))?;
        let run = (&start, &credential);
        let refused = run_container(&workers, &main, &writable, run, &program, 49_152);
        assert_eq!(
            refused,
            Err(eawf_jail::windows::request::RequestError::ToolMissing { program: "git.exe" })
        );
        Ok(())
    }

    #[test]
    fn a_junction_in_place_of_a_run_folder_is_refused_at_the_next_launch()
    -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = resolved(root.path());
        let (target, run) = (base.join("operator"), "RUN-00000001".parse()?);
        fs::create_dir_all(&target)?;
        let tree = eawf_git::worktree::TaskWorktree {
            path: base.join("tree"),
            branch: "feature/abc-0001".to_owned(),
            git_dir: base.join("admin"),
        };
        fs::create_dir_all(&tree.path)?;
        fs::create_dir_all(&tree.git_dir)?;
        for name in ["home", "tmp", "cache", r"home\AppData"] {
            let runs = base.join(name.replace('\\', "-"));
            let folders = RunFolders::create(&runs, &"ABC".parse()?, &run)?;
            Writable::of(&folders, &tree)?;
            let folder = folders.dir.join(name);
            fs::remove_dir_all(&folder)?;
            let made = eawf_layout::process::command("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .args([&folder, &target])
                .stdin(std::process::Stdio::null())
                .output()?;
            assert!(made.status.success(), "{name}: {made:?}");

            // A hub that restarted creates the folders again.
            let folders = RunFolders::create(&runs, &"ABC".parse()?, &run)?;
            let refused = Writable::of(&folders, &tree);
            assert!(
                matches!(
                    &refused,
                    Err(eawf_jail::LaunchError::JailUnavailable { reason, .. })
                        if reason.contains(&text(&folder))
                ),
                "{name}: {refused:?}"
            );
            assert_eq!(fs::read_dir(&target)?.count(), 0, "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_junction_in_place_of_a_file_the_hub_makes_is_removed_and_not_followed()
    -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (home, target) = (root.path().join("home"), root.path().join("operator"));
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&target)?;
        file(&target.join("kept"))?;
        let made = eawf_layout::process::command("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .args([&home.join("config.toml.new"), &target])
            .stdin(std::process::Stdio::null())
            .output()?;
        assert!(made.status.success(), "{made:?}");

        drop(super::fresh_file(&home, "config.toml.new")?);

        assert!(fs::symlink_metadata(home.join("config.toml.new"))?.is_file());
        assert!(target.join("kept").is_file());
        Ok(())
    }

    #[test]
    fn a_program_folder_above_the_home_is_found_in_any_case() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = resolved(root.path());
        let home = base.join("Operator");
        fs::create_dir_all(&home)?;
        let folder = base.join("operator").display().to_string().to_uppercase();
        let program = WorkerProgram {
            program: Path::new(&folder).join("codex.exe").into_os_string(),
            args: Vec::new(),
            folders: Vec::new(),
            contract: None,
        };
        assert!(super::exposing(&program, &home).is_some(), "{folder}");
        assert!(super::holds(Path::new(&folder), &home), "{folder}");
        let mut beside = program;
        beside.program = base.join(r"tools\codex.exe").into_os_string();
        assert_eq!(super::exposing(&beside, &home), None);
        Ok(())
    }
}
