//! The four per-instance user roots: configuration, hub home, cache and the
//! hub endpoint.
//!
//! This is the only code that builds these paths. None of them lies under
//! `~/.eawf/` or `~/.eawfd/`, which the 0.7 line owns.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::env::Env;
use crate::instance::Instance;

/// The socket path length, in bytes, from which [`User::roots`] moves a
/// Unix hub socket to a short-root folder: the size of `sun_path` on
/// macOS, counting its terminating NUL, so a bindable socket path is at
/// most 103 bytes long. Linux allows 108; the smaller size applies on
/// every Unix, so one rule places the socket on both and the Linux tests
/// exercise the fallback macOS needs.
pub const SOCKET_PATH_LIMIT: usize = 104;

/// The short root a socket folder falls back to when the socket path in it
/// is too long. `/tmp` rather than `TMPDIR`, which macOS points at a
/// per-user folder about 50 bytes deep.
const SHORT_TEMP_ROOT: &str = "/tmp";

/// The short root of a Run's proxy socket. The jail puts an empty folder
/// over `/var`, while its `/tmp` is a folder the Run writes, in which a Run
/// could put a link where the socket is mounted.
const RUN_SHORT_ROOT: &str = "/var/tmp";

/// The name of a short-root socket folder before its 16 hex digits.
const SHORT_FOLDER_PREFIX: &str = "eawf-";

/// The name of the Claude token file in the hub home.
const CLAUDE_TOKEN_FILE: &str = "claude-token";

/// The instance whose Windows pipe name carries no instance part.
const DEFAULT_INSTANCE: &str = "default";

/// The operating system whose column of the user table applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum System {
    /// Linux and every other Unix but macOS: the XDG base directories.
    Linux,
    /// macOS: `~/Library` for state and cache.
    MacOs,
    /// Windows: the roaming and local application data folders.
    Windows,
}

impl System {
    /// Returns the system this binary was compiled for.
    #[must_use]
    pub const fn host() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// The path separator of the system, used instead of the host's so that
    /// a Windows path built on Linux reads as it would on Windows.
    const fn separator(self) -> char {
        match self {
            Self::Linux | Self::MacOs => '/',
            Self::Windows => '\\',
        }
    }
}

/// The inputs that place a user's roots: the system, its environment and
/// the user's home folder.
///
/// [`User::roots`] is a pure function of these and an instance, so a caller
/// or a test can resolve any system's roots on any host.
#[derive(Debug, Clone)]
pub struct User {
    /// The system whose table applies.
    pub system: System,
    /// The environment variables read: `EAWF_HOME` on every system,
    /// `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`,
    /// `XDG_RUNTIME_DIR` and `XDG_DATA_HOME` on Linux, `APPDATA` and
    /// `LOCALAPPDATA` on Windows.
    pub env: Env,
    /// The user's home folder, absolute.
    pub home: PathBuf,
}

impl User {
    /// Returns the inputs of the current process: the compiled system, the
    /// process environment and the home folder the standard library reports.
    ///
    /// # Errors
    ///
    /// Returns [`HomeNotFound`] when the standard library cannot name a
    /// home folder.
    pub fn host() -> Result<Self, HomeNotFound> {
        Ok(Self {
            system: System::host(),
            env: Env::from_process(),
            home: std::env::home_dir().ok_or(HomeNotFound)?,
        })
    }

    /// Resolves the four roots of `instance`.
    ///
    /// With `EAWF_HOME` set, every root lies under that folder on every
    /// system, so a test home touches no user folder. Otherwise the
    /// system's column of the user table applies. An XDG variable that is
    /// empty or not absolute counts as unset, as the XDG base directory
    /// specification asks. On Windows an unset `APPDATA` or `LOCALAPPDATA`
    /// falls back to the default location of that known folder under the
    /// home folder. On Linux and macOS, with or without `EAWF_HOME`, a
    /// socket path of 104 bytes or more moves the socket and `hub.json` to
    /// a folder under `/tmp`, so the socket stays bindable.
    ///
    /// Every returned path names a folder or a file without a trailing
    /// separator, joined with the separator of [`User::system`].
    #[must_use]
    pub fn roots(&self, instance: &Instance) -> UserRoots {
        if let Some(eawf_home) = self.env.get("EAWF_HOME") {
            return self.test_home_roots(eawf_home);
        }
        match self.system {
            System::Linux => self.linux_roots(instance),
            System::MacOs => self.macos_roots(instance),
            System::Windows => self.windows_roots(instance),
        }
    }

    /// Returns the folder that holds one installed Claude worker SDK
    /// folder per SDK version, `<root>/<sdk version>/`. Every instance of
    /// the user shares it, so it carries no instance segment: a version
    /// is installed once whichever instance installs it.
    ///
    /// With `EAWF_HOME` set it is `<EAWF_HOME>/sdk/claude`, so a test home
    /// touches no user folder. Otherwise Linux uses
    /// `${XDG_DATA_HOME:-~/.local/share}/eawf/sdk/claude`, an empty or
    /// relative `XDG_DATA_HOME` counting as unset, macOS
    /// `~/Library/Application Support/eawf/sdk/claude` and Windows
    /// `%LOCALAPPDATA%\eawf\sdk\claude`, an unset `LOCALAPPDATA` falling
    /// back to its default under the home folder. The path is joined with
    /// the separator of [`User::system`] and has no trailing separator.
    #[must_use]
    pub fn claude_sdk_root(&self) -> PathBuf {
        const SDK: [&str; 2] = ["sdk", "claude"];
        if let Some(eawf_home) = self.env.get("EAWF_HOME") {
            return self.join(eawf_home, &SDK);
        }
        let data = match self.system {
            System::Linux => self.xdg("XDG_DATA_HOME").map_or_else(
                || self.join(self.home.as_os_str(), &[".local", "share"]),
                PathBuf::from,
            ),
            System::MacOs => self.join(self.home.as_os_str(), &["Library", "Application Support"]),
            System::Windows => self.env.get("LOCALAPPDATA").map_or_else(
                || self.join(self.home.as_os_str(), &["AppData", "Local"]),
                PathBuf::from,
            ),
        };
        self.join(data.as_os_str(), &["eawf", SDK[0], SDK[1]])
    }

    fn test_home_roots(&self, eawf_home: &OsStr) -> UserRoots {
        let run = self.bindable(self.join(eawf_home, &["run"]));
        UserRoots {
            config: self.join(eawf_home, &["config"]),
            hub_home: PathBuf::from(eawf_home),
            claude_token: self.join(eawf_home, &[CLAUDE_TOKEN_FILE]),
            cache: self.join(eawf_home, &["cache"]),
            endpoint: Endpoint::Socket(self.join(run.as_os_str(), &["hub.sock"])),
            hub_json: self.join(run.as_os_str(), &["hub.json"]),
        }
    }

    fn linux_roots(&self, instance: &Instance) -> UserRoots {
        let name = instance.as_str();
        let base = |variable: &str, fallback: &[&str]| -> PathBuf {
            self.xdg(variable)
                .map_or_else(|| self.join(self.home.as_os_str(), fallback), PathBuf::from)
        };
        let hub_home = self.join(
            base("XDG_STATE_HOME", &[".local", "state"]).as_os_str(),
            &["eawf", name],
        );
        let run = self.bindable(match self.xdg("XDG_RUNTIME_DIR") {
            Some(runtime) => self.join(runtime, &["eawf", name]),
            None => self.join(hub_home.as_os_str(), &["run"]),
        });
        UserRoots {
            config: self.join(
                base("XDG_CONFIG_HOME", &[".config"]).as_os_str(),
                &["eawf", name],
            ),
            cache: self.join(
                base("XDG_CACHE_HOME", &[".cache"]).as_os_str(),
                &["eawf", name],
            ),
            claude_token: self.join(hub_home.as_os_str(), &[CLAUDE_TOKEN_FILE]),
            hub_home,
            endpoint: Endpoint::Socket(self.join(run.as_os_str(), &["hub.sock"])),
            hub_json: self.join(run.as_os_str(), &["hub.json"]),
        }
    }

    fn macos_roots(&self, instance: &Instance) -> UserRoots {
        let name = instance.as_str();
        let home = self.home.as_os_str();
        let run = self.bindable(self.join(home, &[".eawf-run", name]));
        let hub_home = self.join(home, &["Library", "Application Support", "eawf", name]);
        UserRoots {
            config: self.join(home, &[".config", "eawf", name]),
            claude_token: self.join(hub_home.as_os_str(), &[CLAUDE_TOKEN_FILE]),
            hub_home,
            cache: self.join(home, &["Library", "Caches", "eawf", name]),
            endpoint: Endpoint::Socket(self.join(run.as_os_str(), &["hub.sock"])),
            hub_json: self.join(run.as_os_str(), &["hub.json"]),
        }
    }

    fn windows_roots(&self, instance: &Instance) -> UserRoots {
        let name = instance.as_str();
        let known = |variable: &str, fallback: &[&str]| -> PathBuf {
            self.env
                .get(variable)
                .map_or_else(|| self.join(self.home.as_os_str(), fallback), PathBuf::from)
        };
        let roaming = known("APPDATA", &["AppData", "Roaming"]);
        let local = known("LOCALAPPDATA", &["AppData", "Local"]);
        let hub_home = self.join(local.as_os_str(), &["eawf", name]);
        UserRoots {
            config: self.join(roaming.as_os_str(), &["eawf", name]),
            cache: self.join(hub_home.as_os_str(), &["cache"]),
            hub_json: self.join(hub_home.as_os_str(), &["hub.json"]),
            claude_token: self.join(hub_home.as_os_str(), &[CLAUDE_TOKEN_FILE]),
            hub_home,
            endpoint: Endpoint::Pipe(Pipe {
                instance: instance.clone(),
            }),
        }
    }

    /// Returns `run`, the folder of a Unix hub socket, when the socket path
    /// in it is shorter than [`SOCKET_PATH_LIMIT`], else the folder
    /// `/tmp/eawf-<16 hex>` keyed by `run`. The short root is shared by
    /// every user of the machine; `run` differs per user, instance and
    /// `EAWF_HOME`, so its hash keeps them apart. The hub and every client
    /// resolve the endpoint here, so they agree on the fallback. A Windows
    /// `run` is returned unchanged: `/tmp` names no Windows folder.
    ///
    /// `run` is first written in [`lexical_form`], so spellings of one
    /// folder such as `/x/` and `//x` pick one socket.
    fn bindable(&self, run: PathBuf) -> PathBuf {
        if self.system == System::Windows {
            return run;
        }
        let run = lexical_form(run);
        if self.join(run.as_os_str(), &["hub.sock"]).as_os_str().len() < SOCKET_PATH_LIMIT {
            return run;
        }
        self.join(OsStr::new(SHORT_TEMP_ROOT), &[&short_folder(&run)])
    }

    /// Returns an XDG base directory variable when it is set to an
    /// absolute path.
    fn xdg(&self, variable: &str) -> Option<&OsStr> {
        self.env
            .get(variable)
            .filter(|value| value.as_encoded_bytes().first() == Some(&b'/'))
    }

    /// Appends `parts` to `base` with the system's separator. The host's
    /// `Path::join` would put `/` into a Windows path built on Linux.
    fn join(&self, base: &OsStr, parts: &[&str]) -> PathBuf {
        let mut path = OsString::from(base);
        for part in parts {
            path.push(self.system.separator().encode_utf8(&mut [0; 4]));
            path.push(part);
        }
        PathBuf::from(path)
    }
}

/// What a caller is about to do through a hub socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketAccess {
    /// The hub binds: a missing short-root folder is created owner-only.
    Bind,
    /// A client is about to connect: a missing folder stays missing, so
    /// the connect fails as it does for any absent hub.
    Connect,
    /// A client has connected: the folder must exist and still pass. A
    /// folder another user made after the [`SocketAccess::Connect`] check
    /// stays theirs in the sticky `/tmp`, so this check catches it.
    Connected,
}

/// Why a short-root socket folder is not trusted.
#[derive(Debug)]
pub enum SocketFolderFault {
    /// The path is a symbolic link, which another user may have planted.
    Symlink,
    /// The path names something other than a folder.
    NotFolder,
    /// Another user owns the folder.
    ForeignOwner {
        /// The uid that owns the folder.
        owner: u32,
        /// The effective uid of this process.
        uid: u32,
    },
    /// The folder grants its group or other users access.
    OpenMode {
        /// The folder's permission bits.
        mode: u32,
    },
    /// The folder cannot be inspected or created.
    Io(io::Error),
}

/// A short-root socket folder the hub must not bind in and a client must
/// not connect through.
#[derive(Debug)]
pub struct SocketFolderError {
    /// The folder.
    pub folder: PathBuf,
    /// What is wrong with it.
    pub fault: SocketFolderFault,
}

impl fmt::Display for SocketFolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let folder = self.folder.display();
        match &self.fault {
            SocketFolderFault::Symlink => write!(f, "socket folder {folder} is a symbolic link"),
            SocketFolderFault::NotFolder => write!(f, "socket folder {folder} is not a folder"),
            SocketFolderFault::ForeignOwner { owner, uid } => write!(
                f,
                "socket folder {folder} is owned by uid {owner}, not by uid {uid}"
            ),
            SocketFolderFault::OpenMode { mode } => write!(
                f,
                "socket folder {folder} has mode {mode:03o}; its group and others must have no access"
            ),
            SocketFolderFault::Io(error) => write!(f, "socket folder {folder}: {error}"),
        }
    }
}

impl std::error::Error for SocketFolderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.fault {
            SocketFolderFault::Io(error) => Some(error),
            SocketFolderFault::Symlink
            | SocketFolderFault::NotFolder
            | SocketFolderFault::ForeignOwner { .. }
            | SocketFolderFault::OpenMode { .. } => None,
        }
    }
}

/// Checks the folder of the hub socket at `socket`, or of a Run's proxy
/// socket, before the hub binds it or a client connects through it. Only a
/// short-root folder (`/tmp/eawf-<16 hex>`, see [`User::roots`], or that of
/// [`run_socket`]) is checked: its name is predictable, so another local
/// user may have made it first to keep the hub out or to serve a socket of
/// their own. Every other socket folder lies under a root of the user, or
/// is made by the service manager.
///
/// For [`SocketAccess::Bind`] a missing folder is created with mode 0700.
/// For [`SocketAccess::Connect`] a missing folder passes; for
/// [`SocketAccess::Connected`] it is refused. Then the folder
/// must be a real folder, not a symbolic link, owned by the effective uid
/// of this process, with no group or other permission bits.
///
/// # Errors
///
/// Returns [`SocketFolderError`] naming the folder and its
/// [`SocketFolderFault`]: a symbolic link, no folder, another owner, an
/// open mode, or the system error of the inspection or creation.
#[cfg(unix)]
pub fn private_socket_folder(socket: &Path, access: SocketAccess) -> Result<(), SocketFolderError> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    let Some(folder) = short_root_folder(socket) else {
        return Ok(());
    };
    let refuse = |fault| SocketFolderError {
        folder: folder.to_path_buf(),
        fault,
    };
    if access == SocketAccess::Bind {
        // Not recursive: the short root exists, and a folder another user
        // made first must fail the checks below, not be adopted.
        match fs::DirBuilder::new().mode(0o700).create(folder) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(refuse(SocketFolderFault::Io(error))),
        }
    }
    let metadata = match fs::symlink_metadata(folder) {
        Ok(metadata) => metadata,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && access == SocketAccess::Connect =>
        {
            return Ok(());
        }
        Err(error) => return Err(refuse(SocketFolderFault::Io(error))),
    };
    let kind = metadata.file_type();
    if kind.is_symlink() {
        return Err(refuse(SocketFolderFault::Symlink));
    }
    if !kind.is_dir() {
        return Err(refuse(SocketFolderFault::NotFolder));
    }
    let uid = effective_uid().map_err(|error| refuse(SocketFolderFault::Io(error)))?;
    SocketFolderReading {
        owner: metadata.uid(),
        mode: metadata.mode() & 0o777,
    }
    .check(uid)
    .map_err(refuse)
}

/// The owner and permission bits read from an existing short-root socket
/// folder that is a real folder, judged apart from the reading so that a
/// folder of another user, which no unprivileged test can make, is
/// covered too.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketFolderReading {
    /// The uid that owns the folder.
    pub owner: u32,
    /// The folder's permission bits, without the file type.
    pub mode: u32,
}

#[cfg(unix)]
impl SocketFolderReading {
    /// Judges the folder for a process whose effective uid is `uid`: the
    /// owner must be `uid`, root included, and the group and other
    /// permission bits must be clear. The owner is judged first, so a
    /// foreign folder is named as foreign whatever its mode.
    ///
    /// # Errors
    ///
    /// Returns [`SocketFolderFault::ForeignOwner`] when `owner` is not
    /// `uid` and [`SocketFolderFault::OpenMode`] when `mode` grants the
    /// group or others any access.
    pub const fn check(self, uid: u32) -> Result<(), SocketFolderFault> {
        if self.owner != uid {
            return Err(SocketFolderFault::ForeignOwner {
                owner: self.owner,
                uid,
            });
        }
        if self.mode & 0o077 != 0 {
            return Err(SocketFolderFault::OpenMode { mode: self.mode });
        }
        Ok(())
    }
}

/// Why a client has no stream to the hub socket.
#[derive(Debug)]
pub enum SocketConnectError {
    /// The short-root socket folder failed its check before or after the
    /// connect; nothing was sent.
    Folder(SocketFolderError),
    /// The connect failed, such as `NotFound` when no socket exists or
    /// `ConnectionRefused` when no hub listens on it.
    Connect(io::Error),
}

impl fmt::Display for SocketConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(error) => error.fmt(f),
            Self::Connect(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SocketConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            Self::Connect(error) => Some(error),
        }
    }
}

/// Connects to the hub socket at `socket`, the one connect every client
/// uses: [`private_socket_folder`] runs with [`SocketAccess::Connect`]
/// before the connect and with [`SocketAccess::Connected`] after it, and
/// the stream is dropped when the second check fails. The second check
/// closes the gap in which another user creates the missing short-root
/// folder and a socket in it.
///
/// # Errors
///
/// Returns [`SocketConnectError::Folder`] when either check fails and
/// [`SocketConnectError::Connect`] with the system error of the connect.
#[cfg(unix)]
pub fn connect_socket(socket: &Path) -> Result<std::os::unix::net::UnixStream, SocketConnectError> {
    connect_socket_with(socket, |path| std::os::unix::net::UnixStream::connect(path))
}

/// Runs the checks of [`connect_socket`] around `connect`, which opens
/// the stream to `socket`. The connect is a parameter so that the gap
/// the second check closes, a folder made while the connect runs, can be
/// opened on purpose instead of by a race.
///
/// # Errors
///
/// Returns [`SocketConnectError::Folder`] when either check fails, the
/// stream `connect` opened being dropped, and
/// [`SocketConnectError::Connect`] with the error `connect` returned.
#[cfg(unix)]
pub fn connect_socket_with<S>(
    socket: &Path,
    connect: impl FnOnce(&Path) -> io::Result<S>,
) -> Result<S, SocketConnectError> {
    private_socket_folder(socket, SocketAccess::Connect).map_err(SocketConnectError::Folder)?;
    let stream = connect(socket).map_err(SocketConnectError::Connect)?;
    private_socket_folder(socket, SocketAccess::Connected).map_err(SocketConnectError::Folder)?;
    Ok(stream)
}

/// Returns the folder of `socket` when it is a short-root folder that
/// [`User::bindable`] or [`run_socket`] names: `/tmp/eawf-` or
/// `/var/tmp/eawf-` and 16 lowercase hex digits.
#[cfg(unix)]
fn short_root_folder(socket: &Path) -> Option<&Path> {
    let folder = socket.parent()?;
    let key = folder
        .file_name()?
        .to_str()?
        .strip_prefix(SHORT_FOLDER_PREFIX)?;
    let hex = key.len() == 16
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let short = [SHORT_TEMP_ROOT, RUN_SHORT_ROOT]
        .iter()
        .any(|root| folder.parent() == Some(Path::new(root)));
    (hex && short).then_some(folder)
}

/// Returns the effective uid of this process as the owner of a fresh
/// pipe: Linux and macOS give a pipe the uid of the process that opens
/// it, and the standard library, the only dependency here, has no
/// `geteuid`.
#[cfg(unix)]
fn effective_uid() -> io::Result<u32> {
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::MetadataExt as _;

    let (reader, _writer) = io::pipe()?;
    std::fs::File::from(OwnedFd::from(reader))
        .metadata()
        .map(|metadata| metadata.uid())
}

/// The name of the short-root folder that stands in for `folder`:
/// `eawf-<16 hex>`, keyed by its path.
fn short_folder(folder: &Path) -> String {
    let key = fnv1a64(folder.as_os_str().as_encoded_bytes());
    format!("{SHORT_FOLDER_PREFIX}{key:016x}")
}

/// Returns the path of the Unix socket `name` a Run home `home` is served
/// on: in `home` when that path is shorter than [`SOCKET_PATH_LIMIT`], else
/// in the folder `/var/tmp/eawf-<16 hex>` keyed by `home`, which
/// [`private_socket_folder`] makes and checks before the hub binds.
#[must_use]
pub fn run_socket(home: &Path, name: &str) -> PathBuf {
    let socket = home.join(name);
    if socket.as_os_str().len() < SOCKET_PATH_LIMIT {
        return socket;
    }
    Path::new(RUN_SHORT_ROOT)
        .join(short_folder(home))
        .join(name)
}

/// Returns the Unix path `path` without repeated separators, a trailing
/// separator or `.` segments, by text alone: `..` and symbolic links stay,
/// as only the file system could resolve them. A path that is not UTF-8
/// is returned unchanged: the standard library offers no safe split of
/// any other `OsStr` on every host.
fn lexical_form(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    let segments: Vec<&str> = text
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    let joined = segments.join("/");
    PathBuf::from(if text.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    })
}

/// The 64-bit FNV-1a hash. Written out rather than taken from the standard
/// library, whose hasher may change between Rust releases, because the
/// socket folder must be the same for every eawf build of one instance.
fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

/// The four per-instance roots of one user, and the files in them that
/// more than one crate names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRoots {
    /// The configuration folder: the user `config.toml` and `rules.yaml`.
    pub config: PathBuf,
    /// The hub home: the registry, the instance record, logs, Runs and
    /// scratch.
    pub hub_home: PathBuf,
    /// The file in the hub home that holds the operator's one-year Claude
    /// token and nothing else, readable by its owner only.
    pub claude_token: PathBuf,
    /// The cache folder, whose contents may be deleted at any time.
    pub cache: PathBuf,
    /// Where the hub listens.
    pub endpoint: Endpoint,
    /// The hub's diagnostics file: beside the socket, or in the hub home
    /// when the endpoint is a named pipe.
    pub hub_json: PathBuf,
}

/// Where the hub of an instance listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A Unix domain socket at this path.
    Socket(PathBuf),
    /// A Windows named pipe.
    Pipe(Pipe),
}

/// The named pipe of an instance's hub on Windows.
///
/// The pipe name ends with the user's security identifier, which only a
/// Windows call can read, so the caller supplies it to [`Pipe::name`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pipe {
    instance: Instance,
}

impl Pipe {
    /// Returns the full pipe name: `\\.\pipe\eawf-hub-<sid>` for the
    /// `default` instance, `\\.\pipe\eawf-hub-<instance>-<sid>` otherwise.
    ///
    /// `sid` is the string form of the current token's user SID, such as
    /// `S-1-5-21-...`; it keeps two users of one machine apart.
    #[must_use]
    pub fn name(&self, sid: &str) -> String {
        match self.instance.as_str() {
            DEFAULT_INSTANCE => format!(r"\\.\pipe\eawf-hub-{sid}"),
            name => format!(r"\\.\pipe\eawf-hub-{name}-{sid}"),
        }
    }
}

/// The standard library could not name the user's home folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeNotFound;

impl fmt::Display for HomeNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cannot determine the home folder of the current user")
    }
}

impl std::error::Error for HomeNotFound {}
