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
use std::convert::Infallible;
use std::ffi::OsString;
use std::fs::DirBuilder;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use eawf_config::model::{ClaudeAuth, ClaudeDriver, Provider};
use eawf_git::worktree::{self, TaskWorktree};
use eawf_jail::Confinement;
use eawf_jail::activity::Activity;
use eawf_jail::credential::Credential;
use eawf_jail::env::HubEnv;
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_jail::proxy::server::ProxyHandle;
#[cfg(any(windows, test))]
use eawf_jail::windows::probe::{FolderKind, WorkFolder, one_per_drive};
use eawf_jail::windows::spawn::{KnownLimit, Started};
#[cfg(any(windows, test))]
use eawf_layout::Repo;
use eawf_layout::{Env, Instance, User};
use eawf_model::error::DomainError;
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
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, ReadBuf,
};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::index::is_terminal;
use crate::jail::commit::{GateJail, Reported};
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

/// The socket the Run's egress proxy listens on, in the Run home; on macOS
/// and Windows the proxy listens on a loopback port and makes no file.
const PROXY_SOCKET: &str = "proxy.sock";

/// The relay program's name, shipped beside the hub.
#[cfg(target_os = "linux")]
const RELAY: &str = "eawf-jail-relay";

/// The memory a worker Run's process tree may use: 4 GiB.
const MEMORY_MAX_BYTES: u64 = 4 << 30;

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
        #[cfg(windows)]
        let env = with_path(env);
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
fn variable<'a>(env: &'a HubEnv, name: &str) -> Option<&'a std::ffi::OsStr> {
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
    let home = resolved(home);
    let own = Path::new(&program.program);
    program
        .folders
        .iter()
        .map(PathBuf::as_path)
        .chain(own.parent().filter(|_| own.is_absolute()))
        .find(|folder| lies_in(&home, &resolved(folder)))
        .map(Path::to_path_buf)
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
    match std::fs::remove_file(&path) {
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
    /// Whether the interrupted Run it resumes has its `known_limit` row.
    pub limited: bool,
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
    /// user only. On macOS and Windows the folders are named with links
    /// resolved, as the jail matches resolved paths and the Run's
    /// environment and settings name the same folders.
    fn create(runs: &Path, run: &RunKey) -> std::io::Result<Self> {
        #[cfg(not(target_os = "linux"))]
        let runs = {
            std::fs::create_dir_all(runs)?;
            &resolved(runs)
        };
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
                start.limited = false;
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
        limited: AtomicBool::new(start.limited),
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
                    match serve_proxy(start, folders, Arc::clone(&decisions)) {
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
                                #[cfg(not(target_os = "linux"))]
                                proxy_port: loopback_port(&proxy),
                            };
                            let worked = work(&run, launch, retry, &session, &mut controls).await;
                            // The Run's worker is gone; its folder goes
                            // next. On macOS a process that left the
                            // worker's group may live on, and its jail
                            // still opens this proxy's port, which the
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
    /// The loopback port the Run's egress proxy listens on.
    #[cfg(not(target_os = "linux"))]
    proxy_port: u16,
}

/// Serves the egress proxy of the Run `start`, whose Run home is
/// `folders`, recording what it decides in `decisions`. The caller stops
/// it once the Run's worker is gone, before the Run home goes.
///
/// # Errors
///
/// Returns the `jail_unavailable` message of a proxy that cannot listen.
fn serve_proxy(
    start: &Start,
    folders: &RunFolders,
    decisions: Arc<Decisions>,
) -> Result<ProxyHandle, String> {
    let socket = folders.dir.join(PROXY_SOCKET);
    let policy = JailPolicy::compile(
        start.profile,
        start.activity,
        &RunBinding::Task(start.task.clone()),
    );
    let provider = match start.route.provider {
        Provider::Claude => eawf_jail::provider::Provider::Claude,
        Provider::Codex => eawf_jail::provider::Provider::Codex,
    };
    egress::serve(&socket, &policy, provider, &start.egress, decisions).map_err(|error| {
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
    // A turn refused at its launch has no class either, yet no report.
    let settled = match (turn.status, turn.exit_class) {
        (RunStatus::Failed, None) => exit::settle(Some(cap)),
        (_, class) => exit::settle_salvage(cap, class),
    };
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
    let writable = match Writable::of(run.folders, tree) {
        Ok(writable) => writable,
        Err(error) => {
            run.recorder
                .error("jail_unavailable".to_owned(), error.to_string())
                .await;
            return;
        }
    };
    let gate = gate_jail(run.workers, main, run.folders, &writable, start);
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
    let writable = match Writable::of(run.folders, tree) {
        Ok(writable) => writable,
        Err(error) => {
            return (
                Ending::refused("jail_unavailable", error.to_string()),
                Left::default(),
            );
        }
    };
    if start.route.provider == Provider::Codex {
        let written = codex::session::write_home(&run.folders.home);
        #[cfg(not(target_os = "linux"))]
        let written = written.and_then(|()| link_codex_login(&run.folders.home, &start.credential));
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
            let (program, home) = (&start.program.program, &run.folders.home);
            let session_id = &turn.session_id;
            let env = &run.workers.env;
            let (seen, _) = cli_run_paths(run.workers, run.folders);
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
    let Started {
        process: mut worker,
        known_limit,
    } = match start_process(run, main, &writable, program) {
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
    let (stdin, stdout) = match worker.streams() {
        Ok(streams) => streams,
        Err(message) => {
            worker.kill().await;
            return (
                Ending::refused("jail_unavailable", message),
                Left::default(),
            );
        }
    };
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
            Some(launch) => {
                let (home, tmp) = cli_run_paths(run.workers, run.folders);
                let cli_run = cli::adapter::CliRun {
                    login: launch.login,
                    effort: start.route.effort.clone(),
                    prompt: start.prompt.clone(),
                    pid: worker.process.id(),
                    run: start.run.clone(),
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
    session
        .read(stdout, controls, &mut worker, &mut pipes)
        .await;
    let exited = worker.wait().await;
    // A process the worker left may hold the pipes; the hub does not.
    drop(pipes);
    session.ending(exited)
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
/// `writable`.
#[cfg(target_os = "linux")]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    let (workers, folders, start) = (run.workers, run.folders, run.start);
    let relay = if workers.confinement == Confinement::Jail {
        crate::jail::relay_ready(&workers.relay)?;
        Some(workers.relay.clone())
    } else {
        None
    };
    let jail = run_jail(workers, main, folders, writable, start, program, relay);
    eawf_jail::launch(
        &jail,
        &workers.env,
        &program.program,
        &program.args,
        workers.confinement,
    )
    .map(WorkerProcess::program)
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
    writable: &Writable,
    start: &Start,
    program: &WorkerProgram,
    relay: Option<PathBuf>,
) -> eawf_jail::RunJail {
    eawf_jail::RunJail {
        run: start.run.clone(),
        operator_home: workers.operator_home.clone(),
        run_home: writable.home.clone(),
        run_tmp: writable.tmp.clone(),
        proxy_socket: folders.dir.join(PROXY_SOCKET),
        relay,
        main_checkout: main.to_path_buf(),
        workspace: eawf_jail::Workspace::Worktree {
            path: writable.worktree.clone(),
            git_admin: writable.git_admin.clone(),
        },
        toolchain_dirs: program.folders.clone(),
        toolchain_cache: writable.cache.clone(),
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
    writable: &Writable,
    start: &Start,
) -> GateJail {
    GateJail {
        jail: run_jail(
            workers,
            main,
            folders,
            writable,
            start,
            &start.program,
            None,
        ),
        hub: workers.env.clone(),
        confinement: workers.confinement,
    }
}

/// Returns the gate jail off Linux, where the jail launcher starts no
/// hook, as it starts nothing outside a worker Run.
#[cfg(not(target_os = "linux"))]
fn gate_jail(
    _workers: &Workers,
    _main: &Path,
    _folders: &RunFolders,
    _writable: &Writable,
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

/// Starts `program`, a worker program of `run`, in its seatbelt jail,
/// working in the Task worktree of the main checkout `main` with the folders
/// `writable`.
#[cfg(target_os = "macos")]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    let workers = run.workers;
    let sandbox = run_sandbox(workers, main, writable, run.start, program, run.proxy_port);
    eawf_jail::macos::launch_run(
        &sandbox,
        &workers.env,
        &program.program,
        &program.args,
        workers.confinement,
    )
    .map(WorkerProcess::program)
}

/// Returns the seatbelt jail of one process of the Run `start`, working in
/// the Task worktree `tree` of the main checkout `main` with the toolchain
/// folders of `program`, its one route out the egress proxy on the
/// loopback port `proxy_port`. Seatbelt matches resolved paths, so every
/// path it matches is named with its links resolved.
// Built for the Linux tests too, which check what it renders.
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
fn run_sandbox(
    workers: &Workers,
    main: &Path,
    writable: &Writable,
    start: &Start,
    program: &WorkerProgram,
    proxy_port: u16,
) -> eawf_jail::macos::RunSandbox {
    eawf_jail::macos::RunSandbox {
        run: start.run.clone(),
        operator_home: resolved(&workers.operator_home),
        run_home: writable.home.clone(),
        run_tmp: writable.tmp.clone(),
        proxy_port,
        main_checkout: resolved(main),
        workspace: eawf_jail::macos::Workspace::Worktree {
            path: writable.worktree.clone(),
            git_admin: writable.git_admin.clone(),
        },
        toolchain_dirs: program
            .folders
            .iter()
            .map(|folder| resolved(folder))
            .collect(),
        toolchain_cache: writable.cache.clone(),
        credential: match &start.credential {
            Credential::Codex { file } => Credential::Codex {
                file: resolved(file),
            },
            // The Claude login is read from the keychain, and its folder
            // is only named to the program.
            Credential::Claude { .. } | Credential::ApiKey(_) => start.credential.clone(),
        },
        limits: eawf_jail::macos::Limits {
            tasks_max: TASKS_MAX,
        },
    }
}

/// Starts `program`, a worker program of `run`, in a container of its own
/// with the Run's job limits, working in the Task worktree `tree` of the
/// main checkout `main`. A limit that did not apply comes back with the
/// started worker.
#[cfg(windows)]
fn start_process(
    run: &RunContext<'_>,
    main: &Path,
    writable: &Writable,
    program: &WorkerProgram,
) -> Result<Started<WorkerProcess>, eawf_jail::LaunchError> {
    use eawf_jail::windows::spawn::{JOB_PLAN, Mxc, start};

    let workers = run.workers;
    if workers.confinement != Confinement::Jail {
        return start_unjailed(run, writable, program).map(WorkerProcess::program);
    }
    let request = run_container(workers, main, writable, run.start, program, run.proxy_port)
        .and_then(|container| container.request(&workers.env))
        .map_err(unfit)?;
    let Started {
        process,
        known_limit,
    } = start(&Mxc, &request, JOB_PLAN)?;
    Ok(Started {
        process: WorkerProcess {
            process: Process::Container {
                id: process.id(),
                container: Some(process),
            },
            exited: None,
        },
        known_limit,
    })
}

/// Starts `program` with the folders and variables of `run` but no
/// container, on top of the hub's own environment, for a test build's
/// `Confinement::Off`; a release build has no such value.
#[cfg(windows)]
fn start_unjailed(
    run: &RunContext<'_>,
    writable: &Writable,
    program: &WorkerProgram,
) -> Result<Child, eawf_jail::LaunchError> {
    use std::process::Stdio;

    use eawf_jail::env::{RunEnv, jail_env};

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
                credential: &run.start.credential,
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
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| eawf_jail::LaunchError::JailUnavailable {
            backend: eawf_jail::Backend::Mxc,
            reason: format!(
                "cannot start {}: {error}",
                Path::new(&program.program).display()
            ),
        })
}

/// Returns the container of one process of the Run `start`, working in the
/// Task worktree `tree` of the main checkout `main`: it reads the tools on
/// the hub's `PATH` and the folders of `program`, and its one route out is
/// the egress proxy on the loopback port `proxy_port`. The container's
/// policy matches resolved paths, so every path is named with its links
/// resolved.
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
    start: &Start,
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
        workspace: Workspace::Worktree {
            path: PolicyPath::from_host(&writable.worktree)?,
            git_admin: PolicyPath::from_host(&writable.git_admin)?,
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
        credential: start.credential.clone(),
        proxy_port,
    })
}

/// The input a worker reads the hub's lines from.
type WorkerInput = Box<dyn AsyncWrite + Send + Unpin>;

/// The output the hub reads a worker's protocol from.
type WorkerOutput = Box<dyn AsyncRead + Send + Unpin>;

/// The senders whose drop cuts a worker's input and output pipe: see
/// [`Cuttable`].
type Pipes = (oneshot::Sender<Infallible>, oneshot::Sender<Infallible>);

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
    /// ends or the hub stops the worker, killing `worker` when it outlives
    /// a closed input by [`EXIT_GRACE`]. A process that left the worker's
    /// tree can hold the output open after that kill, so the hub reads on
    /// for [`OUTPUT_DRAIN`], then cuts `pipes` and gives a driver's session
    /// as long again to hand over what it read.
    async fn read(
        &mut self,
        stdout: impl AsyncRead + Unpin,
        controls: &mut mpsc::UnboundedReceiver<Control>,
        worker: &mut WorkerProcess,
        pipes: &mut Option<Pipes>,
    ) {
        let mut lines = BufReader::new(stdout).lines();
        let mut kill_at: Option<Instant> = None;
        let mut drain_until: Option<Instant> = None;
        let mut controls_open = true;
        loop {
            // A worker whose input broke is still cancelled and watched.
            let working = kill_at.is_none() && drain_until.is_none();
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
                    if self.report.is_some() && working {
                        self.stdin = None;
                        kill_at = Some(Instant::now() + EXIT_GRACE);
                    }
                }
                control = controls.recv(), if controls_open && working => {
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
                    worker.kill().await;
                    kill_at = None;
                    drain_until = Some(Instant::now() + OUTPUT_DRAIN);
                }
                () = sleep_until(drain_until), if drain_until.is_some() => {
                    if pipes.take().is_none() {
                        break;
                    }
                    drain_until = Some(Instant::now() + OUTPUT_DRAIN);
                }
                () = tokio::time::sleep_until(self.stall.due()), if working => {
                    if self.stalled(worker).await {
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
                false
            }
            Fired::Cancel => {
                if until.is_none() {
                    let message = "stall_wall_time: the Run sent no event until its wall time";
                    self.stopped(Stop::Cancelled, "stall_wall_time", message.to_owned());
                }
                worker.kill().await;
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
    /// input is gone, or that left it unread for [`WRITE_GRACE`], gets
    /// nothing more.
    async fn write_line(&mut self, line: &[u8]) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        let sent = tokio::time::timeout(WRITE_GRACE, async {
            stdin.write_all(line).await?;
            stdin.flush().await
        });
        if !matches!(sent.await, Ok(Ok(()))) {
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

/// The process of one worker and, once the hub reaped it, how it exited.
struct WorkerProcess {
    process: Process,
    /// Whether it exited with success; `None` until it is reaped.
    exited: Option<bool>,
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

    /// Returns whether the worker exited with success, `None` while it
    /// runs.
    fn exit(&mut self) -> std::io::Result<Option<bool>> {
        match self {
            Self::Program(child) => Ok(child.try_wait()?.map(|status| status.success())),
            #[cfg(windows)]
            Self::Container { container, .. } => match container {
                Some(container) => Ok(container.try_wait()?.map(|code| code == 0)),
                None => Ok(Some(false)),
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
                exited: None,
            },
            known_limit: None,
        }
    }

    /// Takes the hub's ends of the worker's input and output. The error
    /// output of a container is read and dropped, as nothing else empties
    /// its pipe and a worker that fills it would stop.
    ///
    /// # Errors
    ///
    /// Returns why the hub cannot use the streams.
    fn streams(&mut self) -> Result<(WorkerInput, WorkerOutput), String> {
        let unpiped = || "the worker's standard streams are not piped".to_owned();
        let text = |error: std::io::Error| error.to_string();
        match &mut self.process {
            Process::Program(child) => {
                let stdin = child.stdin.take().ok_or_else(unpiped)?;
                let stdout = child.stdout.take().ok_or_else(unpiped)?;
                Ok((
                    Box::new(ChildStdin::from_std(stdin).map_err(text)?),
                    Box::new(ChildStdout::from_std(stdout).map_err(text)?),
                ))
            }
            #[cfg(windows)]
            Process::Container { container, .. } => {
                let container = container.as_mut().ok_or_else(unpiped)?;
                let stdin = container.take_stdin().ok_or_else(unpiped)?;
                let stdout = container.take_stdout().ok_or_else(unpiped)?;
                let mut stderr = container.take_stderr().ok_or_else(unpiped)?;
                std::thread::Builder::new()
                    .name("eawf-worker-err".to_owned())
                    .spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()))
                    .map_err(text)?;
                Ok((
                    Box::new(bridge_input(stdin).map_err(text)?),
                    Box::new(bridge_output(stdout).map_err(text)?),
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
            return self.reaped(exited.unwrap_or(false)).await;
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
                Ok(Some(success)) => self.reaped(success).await,
                Ok(None) => tokio::time::sleep(EXIT_POLL).await,
                Err(_) => self.exited = Some(false),
            }
        }
    }

    /// Records that the worker, reaped this moment, exited with `success`,
    /// and on macOS kills what is left of its group: what it left behind
    /// when it ended by itself, or a process forked while a kill was
    /// signalling the group. On Windows it ends the worker's container with
    /// what is left in it.
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::unused_async, reason = "the Linux jail left nothing to end")
    )]
    async fn reaped(&mut self, success: bool) {
        self.exited = Some(success);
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
    /// Returns whether it exited with success.
    async fn wait(&mut self) -> bool {
        let deadline = Instant::now() + EXIT_GRACE;
        loop {
            if let Some(success) = self.exited {
                return success;
            }
            match self.process.exit() {
                Ok(Some(success)) => self.reaped(success).await,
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
    use std::process::Stdio;

    let mut kill = tokio::process::Command::from(eawf_layout::process::command("/bin/kill"));
    kill.args(["-KILL", "--"])
        .arg(format!("-{leader}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Err(error) = kill.status().await {
        tracing::warn!(leader, %error, "SIGKILL was not sent to the Run's process group");
    }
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

    use eawf_model::keys::RunKey;
    use eawf_model::run::{RunBinding, RunRecord};
    use eawf_model::status::RunStatus;
    use eawf_store::log::NewRecord;
    use eawf_store::record::{Body, EntityCreated, EntityRow, RequestStamp};

    use super::{
        Containment, Launcher, NotLaunchable, Recorder, RunFolders, WorkerProgram, Workers,
        Writable, bridge_input, bridge_output, cli_run_paths, codex_script, cuttable,
        link_codex_login, run_sandbox, with_path,
    };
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
        let mut start =
            crate::ops::dispatch::start_for(&fixture.hub, &state, &TASK.parse()?, run.clone())
                .map_err(|no_start| format!("{no_start:?}"))?;
        let workers = &fixture.hub.workers;
        let folders = RunFolders::create(&workers.runs, &run)?;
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
        start.credential = Credential::Codex {
            file: link.join("operator/.codex/auth.json"),
        };

        let sandbox = run_sandbox(
            workers,
            &link.join("ABC"),
            &Writable::of(&folders, &tree)?,
            &start,
            &program,
            49_152,
        );

        let run_dir = workers.runs.join(run.as_str());
        assert_eq!(sandbox.run, run);
        assert_eq!(sandbox.operator_home, workers.operator_home);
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
                "f=\"{folder}\" && case \"$f\" in */RUN-*|*/abc-0001) ;; *) false;; esac && cd / && mv \"$f\" \"$f.aside\" && ln -s '{}' \"$f\"",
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
            let folders = RunFolders::create(&runs, &run)?;
            let writable = Writable::of(&folders, &tree)?;
            let real = base.join("real").join(name);
            assert_eq!(writable.tmp, real.join("RUN-00000001/tmp"));
            assert_eq!(writable.worktree, tree.path, "the path the worker is told");

            let folder = match name {
                "tree" => tree.path.clone(),
                "admin" => tree.git_dir.clone(),
                name => folders.dir.join(name),
            };
            fs::remove_dir(&folder)?;
            symlink(&target, &folder)?;
            // A hub that restarted creates the folders again.
            let folders = RunFolders::create(&runs, &run)?;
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
            ("config.toml", crate::worker::codex::session::write_home),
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

        use crate::worker::cli::{adapter, argv};

        let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        let run = "RUN-00000001".parse()?;
        let start = crate::ops::dispatch::start_for(&fixture.hub, &state, &TASK.parse()?, run)
            .map_err(|no_start| format!("{no_start:?}"))?;
        let root = tempfile::tempdir()?;
        let (home, target) = (root.path().join("home"), root.path().join("target"));
        fs::create_dir_all(&home)?;
        fs::write(&target, "the operator's")?;
        let settings = home.join(argv::SETTINGS_FILE);
        // Stands for a process an earlier worker left, which acts while the
        // hub waits for claude.
        let claude = root.path().join("claude");
        fs::write(
            &claude,
            format!(
                "#!/bin/sh\nln -s '{}' '{}'\necho '{{\"authMethod\":\"claude.ai\"}}'\n",
                target.display(),
                settings.display()
            ),
        )?;
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))?;
        let env: HubEnv = [("PATH".into(), "/usr/bin:/bin".into())]
            .into_iter()
            .collect();

        adapter::command(
            claude.as_os_str(),
            &start.route,
            &home,
            &home,
            "session",
            argv::TurnKind::Salvage,
            &env,
        )
        .await?;

        assert_eq!(fs::read_to_string(&target)?, "the operator's");
        assert!(!fs::symlink_metadata(&settings)?.is_symlink());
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
    fn shell_worker(script: &str) -> Result<Launcher, Box<dyn Error>> {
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_run_paths_follow_seen_home() -> TestResult {
        let root = tempfile::tempdir()?;
        let folders = RunFolders::create(&root.path().join("runs"), &"RUN-00000001".parse()?)?;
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
        let run_dir = root.path().join("runs/RUN-00000001");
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
        let login = operator.join(r".claude\.credentials.json");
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
        let folders = RunFolders::create(&workers.runs, &run)?;
        let program = WorkerProgram {
            program: node.join("node.exe").into_os_string(),
            args: vec![bundle.join("worker.mjs").into_os_string()],
            folders: vec![node.clone(), bundle.clone(), sdk.clone()],
            contract: None,
        };
        let start = Start {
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
            credential: Credential::Claude {
                folder: operator.join(".claude"),
                file: login.clone(),
            },
            egress: Egress {
                git_remote: None,
                granted: Vec::new(),
            },
            program: program.clone(),
            prompt: "The work.".to_owned(),
            token_cap: None,
            resume: None,
            limited: false,
            retry_of: None,
        };

        let writable = Writable::of(&folders, &tree)?;
        let request = run_container(&workers, &main, &writable, &start, &program, 49_152)?
            .request(&workers.env)?;

        assert_eq!(request.process.cwd, text(&tree.path));
        let run_dir = base.join(r"hub\runs\RUN-00000001");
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
        for folder in [&node, &git.join("cmd"), &sdk, &bundle, &main, &login] {
            assert!(
                filesystem.readonly_paths.contains(&text(folder)),
                "{}: {filesystem:?}",
                folder.display()
            );
        }
        for folder in [
            base.join("hub"),
            operator.join(r"AppData\Roaming\eawf"),
            state_folder.to_path_buf(),
            operator.join(".ssh"),
        ] {
            assert!(
                filesystem.denied_paths.contains(&text(&folder)),
                "{}: {filesystem:?}",
                folder.display()
            );
        }
        assert_eq!(
            request.network.runtime_config.network_proxy,
            "http://127.0.0.1:49152"
        );
        for folder in [r"home\AppData\Roaming", r"home\AppData\Local"] {
            assert!(run_dir.join(folder).is_dir(), "{folder}");
        }

        fs::remove_file(git.join(r"cmd\git.exe"))?;
        let refused = run_container(&workers, &main, &writable, &start, &program, 49_152);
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
            let folders = RunFolders::create(&runs, &run)?;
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
            let folders = RunFolders::create(&runs, &run)?;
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
        let mut beside = program;
        beside.program = base.join(r"tools\codex.exe").into_os_string();
        assert_eq!(super::exposing(&beside, &home), None);
        Ok(())
    }
}
