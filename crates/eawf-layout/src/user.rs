//! The four per-instance user roots: configuration, hub home, cache and the
//! hub endpoint.
//!
//! This is the only code that builds these paths. None of them lies under
//! `~/.eawf/` or `~/.eawfd/`, which the 0.7 line owns.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;

use crate::env::Env;
use crate::instance::Instance;

/// The size of `sun_path` on macOS, counting its terminating NUL, so a
/// bindable socket path is at most 103 bytes long.
const SUN_PATH_MAX: usize = 104;

/// The short root a macOS socket falls back to when the path under the home
/// folder is too long. `/tmp` rather than `TMPDIR`, which macOS points at a
/// per-user folder about 50 bytes deep.
const SHORT_TEMP_ROOT: &str = "/tmp";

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
    /// `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` and
    /// `XDG_RUNTIME_DIR` on Linux, `APPDATA` and `LOCALAPPDATA` on Windows.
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
    /// home folder.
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

    fn test_home_roots(&self, eawf_home: &OsStr) -> UserRoots {
        let run = self.join(eawf_home, &["run"]);
        UserRoots {
            config: self.join(eawf_home, &["config"]),
            hub_home: PathBuf::from(eawf_home),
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
        let run = match self.xdg("XDG_RUNTIME_DIR") {
            Some(runtime) => self.join(runtime, &["eawf", name]),
            None => self.join(hub_home.as_os_str(), &["run"]),
        };
        UserRoots {
            config: self.join(
                base("XDG_CONFIG_HOME", &[".config"]).as_os_str(),
                &["eawf", name],
            ),
            cache: self.join(
                base("XDG_CACHE_HOME", &[".cache"]).as_os_str(),
                &["eawf", name],
            ),
            hub_home,
            endpoint: Endpoint::Socket(self.join(run.as_os_str(), &["hub.sock"])),
            hub_json: self.join(run.as_os_str(), &["hub.json"]),
        }
    }

    fn macos_roots(&self, instance: &Instance) -> UserRoots {
        let name = instance.as_str();
        let home = self.home.as_os_str();
        let mut run = self.join(home, &[".eawf-run", name]);
        if self.join(run.as_os_str(), &["hub.sock"]).as_os_str().len() >= SUN_PATH_MAX {
            // The short root is shared by every user of the machine, so the
            // folder is keyed by the home folder, which differs per user.
            let user_key = format!("eawf-{:016x}", fnv1a64(home.as_encoded_bytes()));
            run = self.join(OsStr::new(SHORT_TEMP_ROOT), &[&user_key, name]);
        }
        UserRoots {
            config: self.join(home, &[".config", "eawf", name]),
            hub_home: self.join(home, &["Library", "Application Support", "eawf", name]),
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
            hub_home,
            endpoint: Endpoint::Pipe(Pipe {
                instance: instance.clone(),
            }),
        }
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

/// The four per-instance roots of one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRoots {
    /// The configuration folder: the user `config.toml` and `rules.yaml`.
    pub config: PathBuf,
    /// The hub home: the registry, the instance record, logs, Runs and
    /// scratch.
    pub hub_home: PathBuf,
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
