//! The boot path of `eawfd`: select the instance, take the single-instance
//! claim, bind before any repository work, then serve until idle.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eawf_jail::windows::probe::{PATH_CHECK, PATH_HIDDEN};
use eawf_layout::{
    BUILD_INSTANCE, Endpoint, HomeNotFound, Instance, InstanceError, Repo, Selection,
    TEST_INSTANCE, User, UserRoots,
};
use eawf_model::error::ExitCode;
use eawf_model::protocol::HubExecutable;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime};
use tracing_subscriber::fmt::writer::MakeWriterExt as _;

#[cfg(unix)]
use crate::diagnostics::{self, Claim};
use crate::diagnostics::{HubJson, HubLog};
use crate::instance::{InstanceRecord, RecordError};
use crate::runtime;

/// The executable this hub process was started from, recorded once at
/// boot by [`record_executable`].
static EXECUTABLE: OnceLock<Option<HubExecutable>> = OnceLock::new();

/// Records the identity of the file this process was started from, the
/// first time it is called, and returns it; `None` when the file or its
/// metadata cannot be read, which is logged.
fn record_executable() -> Option<&'static HubExecutable> {
    EXECUTABLE
        .get_or_init(|| {
            let read = env::current_exe()
                .and_then(fs::canonicalize)
                .map(Repo::without_verbatim_prefix)
                .and_then(|path| fs::metadata(&path).map(|metadata| (path, metadata)));
            match read {
                Ok((path, metadata)) => HubExecutable::from_metadata(path, &metadata),
                Err(error) => {
                    tracing::warn!(%error, "cannot read the hub's own executable");
                    None
                }
            }
        })
        .as_ref()
}

/// Returns the identity of the executable recorded at boot; `None` for a
/// hub served inside another process, which never boots, or when boot
/// could not read it.
#[must_use]
pub fn executable() -> Option<&'static HubExecutable> {
    EXECUTABLE.get()?.as_ref()
}

/// The command line `eawfd` accepts.
pub const USAGE: &str = "usage: eawfd [--instance <name>] [--background]\n       eawfd [--instance <name>] hub run --foreground";

/// The hub drains and exits after this long with no open connection:
/// every session, Run, job and question reaches the hub over one, and so
/// does a subscribed view. The next connection starts it again through
/// the supervisor.
const IDLE_EXIT: Duration = Duration::from_secs(30 * 60);

/// How long the hub keeps serving open connections after a drain, so
/// the drain's answer is written before the process exits.
const DRAIN_ANSWER_GRACE: Duration = Duration::from_millis(200);

/// The soft open-files limit the hub raises itself to, capped by the hard
/// limit; the macOS default soft limit is far lower.
#[cfg(unix)]
const OPEN_FILES_TARGET: u64 = 8192;

/// The log's path below the hub home.
const LOG_FILE: [&str; 2] = ["log", "hub.log"];

/// How the hub was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// By the service supervisor: log to `hub.log` only.
    Supervised,
    /// `--background`, the Windows logon entry's form: as supervised.
    Background,
    /// `hub run --foreground`, for development and tests: every log line
    /// also goes to standard error.
    Foreground,
}

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// `--instance <name>`, as given.
    pub instance: Option<String>,
    /// How the hub was started.
    pub mode: Mode,
    /// The file stem of the binary, such as `eawfd-dev`, which selects an
    /// instance when nothing earlier does.
    pub program: Option<String>,
}

/// A command line `eawfd` does not accept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UsageError(String);

impl Args {
    /// Parses the process arguments, the program path first.
    ///
    /// # Errors
    ///
    /// Returns [`UsageError`] for an argument that is not UTF-8, an unknown
    /// word, `--instance` without a value, `hub run` without
    /// `--foreground` or the reverse, and `--background` with
    /// `--foreground`.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, UsageError> {
        let mut args = args.into_iter();
        let program = args.next().and_then(|path| {
            Path::new(&path)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        });
        let mut words = Vec::new();
        for arg in args {
            let word = arg
                .into_string()
                .map_err(|arg| UsageError(format!("argument {arg:?} is not UTF-8")))?;
            words.push(word);
        }
        let mut instance = None;
        let (mut background, mut foreground, mut hub_run) = (false, false, false);
        let mut words = words.into_iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--instance" => {
                    instance = Some(words.next().ok_or_else(|| {
                        UsageError("--instance needs an instance name".to_owned())
                    })?);
                }
                "--background" => background = true,
                "--foreground" => foreground = true,
                "hub" => {
                    if words.next().as_deref() != Some("run") {
                        return Err(UsageError("hub must be followed by run".to_owned()));
                    }
                    hub_run = true;
                }
                other => return Err(UsageError(format!("unexpected argument {other:?}"))),
            }
        }
        let mode = match (background, foreground, hub_run) {
            (false, false, false) => Mode::Supervised,
            (true, false, false) => Mode::Background,
            (false, true, true) => Mode::Foreground,
            _ => {
                return Err(UsageError(
                    "use either --background or hub run --foreground".to_owned(),
                ));
            }
        };
        Ok(Self {
            instance,
            mode,
            program,
        })
    }
}

/// Why the hub could not start.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// The user's home folder is unknown.
    #[error(transparent)]
    Home(#[from] HomeNotFound),
    /// The selected instance name is not valid.
    #[error("instance {name:?}: {source}")]
    Instance {
        /// The name as selected.
        name: String,
        /// Why it is refused.
        source: InstanceError,
    },
    /// `instance.json` exists but cannot be read.
    #[error(transparent)]
    Record(#[from] RecordError),
    /// A file or folder the hub needs cannot be created or written.
    #[error("{what} {}: {source}", path.display())]
    Io {
        /// What failed.
        what: &'static str,
        /// The file or folder.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
    /// The short-root socket folder is not private to this user.
    #[error(transparent)]
    SocketFolder(#[from] eawf_layout::SocketFolderError),
    /// This build cannot listen on the endpoint.
    #[error("this build has no listener for {0}")]
    NoTransport(String),
    /// The log subscriber or the runtime cannot be set up.
    #[error("{0}")]
    Setup(String),
}

/// Runs `eawfd` with the process arguments and returns its exit status: 0
/// when it served until idle or another hub of the instance runs, 1 for a
/// command line it does not accept, 5 when it could not start.
///
/// With [`PATH_CHECK`] and at most one folder as its arguments it starts no
/// hub: it exits 0 when the folder resolves, else [`PATH_HIDDEN`]. The Windows jail's
/// backend probe runs that form inside a container.
pub fn main(args: impl IntoIterator<Item = OsString>) -> std::process::ExitCode {
    let args: Vec<OsString> = args.into_iter().collect();
    if let [_, word, folder @ ..] = args.as_slice()
        && word == PATH_CHECK
        && folder.len() <= 1
    {
        let folder = folder.first().map(Path::new);
        return std::process::ExitCode::from(path_check(folder));
    }
    let code = match Args::parse(args) {
        Ok(args) => match run(&args) {
            Ok(()) => ExitCode::Ok,
            Err(error) => {
                eprintln!("eawfd: {error}");
                ExitCode::InternalError
            }
        },
        Err(error) => {
            eprintln!("eawfd: {error}\n{USAGE}");
            ExitCode::UserError
        }
    };
    std::process::ExitCode::from(code.code())
}

/// Returns the exit status of [`PATH_CHECK`] for `folder`: 0 when it
/// canonicalizes, which on Windows maps it back to its drive letter, else
/// [`PATH_HIDDEN`] with the error printed; 0 with no folder.
fn path_check(folder: Option<&Path>) -> u8 {
    match folder.map(fs::canonicalize) {
        None | Some(Ok(_)) => 0,
        Some(Err(error)) => {
            eprintln!("eawfd: {error}");
            PATH_HIDDEN
        }
    }
}

/// Boots the hub and serves until it is idle.
///
/// # Errors
///
/// Returns [`BootError`] when the instance, its roots or its files cannot
/// be set up, or the endpoint cannot be bound.
pub fn run(args: &Args) -> Result<(), BootError> {
    let user = User::host()?;
    let (instance, record) = select_instance(args, &user)?;
    let roots = user.roots(&instance);
    #[cfg(unix)]
    if let Endpoint::Socket(socket) = &roots.endpoint {
        eawf_layout::private_socket_folder(socket, eawf_layout::SocketAccess::Bind)?;
    }
    if let Some(folder) = roots.hub_json.parent() {
        private_folder(folder).map_err(|source| BootError::Io {
            what: "cannot create the endpoint folder",
            path: folder.to_path_buf(),
            source,
        })?;
    }
    // On Windows the pipe's first instance is the single-instance claim: a
    // lock there would also keep every other reader out of hub.json.
    #[cfg(unix)]
    let mut lock = match diagnostics::claim(&roots.hub_json).map_err(|source| BootError::Io {
        what: "cannot lock",
        path: roots.hub_json.clone(),
        source,
    })? {
        Claim::Held(lock) => lock,
        Claim::Running(pid) => {
            let pid = pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
            println!("hub already running (pid {pid})");
            return Ok(());
        }
    };
    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION");
    #[cfg(unix)]
    lock.write(&HubJson {
        pid,
        version: version.to_owned(),
        started_at: now_rfc3339(),
    })
    .map_err(|source| BootError::Io {
        what: "cannot write",
        path: roots.hub_json.clone(),
        source,
    })?;
    let log_path = LOG_FILE
        .iter()
        .fold(roots.hub_home.clone(), |path, part| path.join(part));
    let log = HubLog::open(&log_path).map_err(|source| BootError::Io {
        what: "cannot open the log",
        path: log_path,
        source,
    })?;
    match args.mode {
        Mode::Foreground => install_log(log.and(io::stderr))?,
        Mode::Supervised | Mode::Background => install_log(log)?,
    }
    tracing::info!(
        instance = instance.as_str(),
        pid,
        version,
        installed_version = record.as_ref().map(|record| record.version.as_str()),
        executable = ?record_executable().map(|executable| &executable.path),
        "hub starting"
    );
    #[cfg(unix)]
    match eawf_platform::process::raise_open_files_limit(OPEN_FILES_TARGET) {
        Ok(soft) => tracing::info!(soft, "open files limit"),
        Err(error) => tracing::warn!(%error, "open files limit not raised"),
    }
    let runtime = runtime::build().map_err(|error| BootError::Setup(error.to_string()))?;
    let writer = eawf_store::record::WriterInfo {
        version: version
            .parse()
            .map_err(|error: eawf_model::seal::FormError| BootError::Setup(error.to_string()))?,
        instance,
    };
    let served = runtime.block_on(listen_and_serve(&roots, writer));
    // This waits for the git calls that still change a worktree, which a new
    // hub must not look at before.
    drop(runtime);
    #[cfg(unix)]
    drop(lock);
    served
}

/// Selects the instance, first match wins: `--instance`, `EAWF_INSTANCE`,
/// the binary name `eawfd-<name>`, the `instance` of
/// `<EAWF_HOME>/instance.json` (else `test`) when `EAWF_HOME` is set, and
/// the instance compiled in. Returns it with the hub home's install
/// record.
fn select_instance(
    args: &Args,
    user: &User,
) -> Result<(Instance, Option<InstanceRecord>), BootError> {
    let selection = eawf_layout::select(
        args.instance.as_deref(),
        args.program.as_deref(),
        "eawfd-",
        &user.env,
    );
    let (name, record) = match selection {
        Selection::Named(name) => (name, None),
        Selection::Home(home) => {
            let record = InstanceRecord::read(&home)?;
            let name = record.as_ref().map_or_else(
                || TEST_INSTANCE.to_owned(),
                |record| record.instance.clone(),
            );
            (name, record)
        }
        Selection::Compiled => (BUILD_INSTANCE.to_owned(), None),
    };
    let instance = Instance::parse(&name).map_err(|source| BootError::Instance { name, source })?;
    let record = match record {
        Some(record) => Some(record),
        None => InstanceRecord::read(&user.roots(&instance).hub_home)?,
    };
    Ok((instance, record))
}

/// Creates `folder` and its missing parents and makes it owner-only: mode
/// 0700 on Unix, so that the folder, not the socket file, keeps other
/// users from connecting, and the owner-only access list on Windows,
/// where the folder is the hub home. An existing folder is narrowed too,
/// such as a hub home `eawf hub install` created first.
fn private_folder(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        fs::create_dir_all(folder)?;
        eawf_platform::windows::acl::make_private(folder)
    }
}

/// Installs the JSON-lines log subscriber writing through `writer`.
fn install_log<W>(writer: W) -> Result<(), BootError>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_writer(writer)
        .try_init()
        .map_err(|error| BootError::Setup(error.to_string()))
}

/// Returns the current time, RFC 3339 in UTC.
fn now_rfc3339() -> String {
    let mut text = String::new();
    // Writing into a String cannot fail.
    let _ = SystemTime.format_time(&mut Writer::new(&mut text));
    text
}

/// Binds the instance's endpoint and serves it until the hub is idle;
/// `writer` names this binary in the log segments it opens.
async fn listen_and_serve(
    roots: &UserRoots,
    writer: eawf_store::record::WriterInfo,
) -> Result<(), BootError> {
    match &roots.endpoint {
        #[cfg(unix)]
        Endpoint::Socket(path) => {
            let listener =
                crate::transport::activated::listen(path).map_err(|source| BootError::Io {
                    what: "cannot bind",
                    path: path.clone(),
                    source,
                })?;
            tracing::info!(endpoint = %path.display(), "hub bound");
            let owner =
                crate::transport::PeerIdentity::Uid(eawf_platform::process::effective_uid());
            serve_until_idle(listener, &roots.hub_home, owner, writer).await;
            Ok(())
        }
        #[cfg(not(unix))]
        Endpoint::Socket(path) => Err(BootError::NoTransport(path.display().to_string())),
        #[cfg(windows)]
        Endpoint::Pipe(pipe) => serve_pipe(pipe, roots, writer).await,
        #[cfg(not(windows))]
        Endpoint::Pipe(_) => Err(BootError::NoTransport("a named pipe".to_owned())),
    }
}

/// Binds the instance's named pipe, then writes `hub.json` and serves
/// until idle. A hub of the same user already on the pipe makes this one
/// exit 0; a pipe another user created first makes it log that user's SID
/// and fail, so the hub exits 5.
#[cfg(windows)]
async fn serve_pipe(
    pipe: &eawf_layout::Pipe,
    roots: &UserRoots,
    writer: eawf_store::record::WriterInfo,
) -> Result<(), BootError> {
    use crate::transport::pipe::{self, BindError};
    let sid = eawf_platform::sid::current_user_sid()
        .map_err(|error| BootError::Setup(format!("cannot read the user SID: {error}")))?;
    let name = pipe.name(&sid);
    match pipe::bind(&name, &sid).await {
        Ok(listener) => {
            let record = HubJson {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                started_at: now_rfc3339(),
            };
            let text = serde_json::to_string(&record)
                .map_err(|error| BootError::Setup(error.to_string()))?;
            fs::write(&roots.hub_json, text + "\n").map_err(|source| BootError::Io {
                what: "cannot write",
                path: roots.hub_json.clone(),
                source,
            })?;
            tracing::info!(endpoint = %name, "hub bound");
            let owner = crate::transport::PeerIdentity::Sid(sid);
            serve_until_idle(listener, &roots.hub_home, owner, writer).await;
            Ok(())
        }
        Err(BindError::Running { .. }) => {
            let pid = fs::read(&roots.hub_json)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<HubJson>(&bytes).ok())
                .map_or_else(|| "unknown".to_owned(), |record| record.pid.to_string());
            tracing::info!(endpoint = %name, pid, "hub already running");
            println!("hub already running (pid {pid})");
            Ok(())
        }
        Err(error @ BindError::Squatted { .. }) => {
            tracing::error!(%error, "hub pipe taken");
            Err(BootError::Setup(error.to_string()))
        }
        Err(BindError::Io(source)) => Err(BootError::Io {
            what: "cannot bind",
            path: PathBuf::from(name),
            source,
        }),
    }
}

/// Builds the registry task, which reads the registry, recovers the Runs
/// of every registered repository that ran one, then serves `listener`
/// until the idle exit. Recovery ends before the first request is served,
/// so no Run is admitted before it; any other repository is loaded on the
/// first request naming it.
async fn serve_until_idle<L: crate::transport::Listener>(
    listener: L,
    hub_home: &Path,
    owner: crate::transport::PeerIdentity,
    writer: eawf_store::record::WriterInfo,
) {
    // One small file read before the hub serves: no connection waits on
    // this worker yet.
    let registry = crate::registry::RegistryTask::load(crate::registry::Identity::running(
        writer.instance.clone(),
        hub_home.to_path_buf(),
    ));
    let workers = crate::worker::supervise::Workers::host(registry.identity());
    let hub = Arc::new(crate::server::Hub::new(crate::server::HubParts {
        owner,
        dispatch: crate::ops::Dispatch::new(&crate::ops::TABLES),
        repos: crate::repo_state::Repos::new(crate::repo_state::Settings::new(writer)),
        registry,
        started_at: std::time::SystemTime::now(),
        workers,
        scheduler: crate::scheduler::queue::Scheduler::new(eawf_platform::memory::available_bytes),
    }));
    crate::recovery::at_boot(&hub).await;
    // The Batches go on from what recovery left.
    crate::scheduler::batch::at_boot(&hub).await;
    let repos = Arc::clone(&hub.repos);
    tokio::select! {
        () = crate::server::serve_until_idle(listener, hub, IDLE_EXIT) => {
            tracing::info!("idle exit: drained after 30 min with no connection");
        }
        () = repos.drained() => {
            // The accept loop is dropped here, but the connection tasks
            // run on, so the drain's answer reaches its client before the
            // runtime ends them.
            tokio::time::sleep(DRAIN_ANSWER_GRACE).await;
            tracing::info!("drained: exiting");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::ffi::OsString;
    use std::io;

    use eawf_jail::windows::probe::{PATH_CHECK, PATH_HIDDEN};

    use super::{Args, USAGE, path_check};

    #[test]
    fn path_check_exits_zero_only_when_the_folder_resolves() -> io::Result<()> {
        let present = env::current_dir()?;
        assert_eq!(path_check(None), 0);
        assert_eq!(path_check(Some(&present)), 0);
        let absent = present.join("no-such-folder");
        assert_eq!(path_check(Some(&absent)), PATH_HIDDEN);
        for (folder, status) in [(present, 0), (absent, PATH_HIDDEN)] {
            let args = ["eawfd".into(), PATH_CHECK.into(), folder.into_os_string()];
            assert_eq!(
                format!("{:?}", super::main(args)),
                format!("{:?}", std::process::ExitCode::from(status))
            );
        }
        Ok(())
    }

    #[test]
    fn path_check_argument_starts_no_hub_and_stays_out_of_the_usage() {
        let args = ["eawfd", PATH_CHECK].map(OsString::from);
        assert!(Args::parse(args.clone()).is_err());
        assert_eq!(
            format!("{:?}", super::main(args)),
            format!("{:?}", std::process::ExitCode::SUCCESS)
        );
        assert!(!USAGE.contains(PATH_CHECK), "{USAGE}");
    }
}
