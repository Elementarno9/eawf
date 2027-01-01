//! The temporary home of a test instance, the `eawfd` process spawned in
//! it, and a blocking JSON-RPC client for its socket.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Env, Instance, SOCKET_PATH_LIMIT, System, User, UserRoots};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use serde_json::{Value, json};
use tempfile::TempDir;

/// The short root a test home falls back to when the temporary folder is
/// too deep for a socket path.
const SHORT_ROOT: &str = "/tmp";

/// The protocol major the install record of a test home names; equal to
/// the major of the hub's protocol constant.
const PROTOCOL_MAJOR: u32 = 1;

/// The install time a test home records. Nothing compares it: a test home
/// is installed once and never upgraded.
const INSTALLED_AT: &str = "2026-01-01T00:00:00Z";

/// The Agent SDK version a home with a worker has installed. Nothing of the
/// SDK is there: the worker never loads it.
const SDK: &str = "0.3.354";

/// The user layer of a home with a worker: who answers, and a Claude login.
const USER_LAYER: &str = "schema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0001\"\n\n[accounts.claude]\nauth = \"subscription\"\n";

/// The variables the hub of a home with a worker keeps of its parent's on
/// Linux and macOS: the temporary folder and the user's service manager. No
/// login, token or setting of the operator is among them.
const KEPT: [&str; 4] = [
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "USER",
];

/// How the name of each variable begins that holds a login, a key or the
/// folder of one, or that marks an agent session. The hub reads `CODEX_HOME`
/// and hands whole families of these names to its workers.
const LOGINS: [&str; 4] = ["ANTHROPIC_", "OPENAI_", "CLAUDE", "CODEX"];

/// The variables that name a folder of the user with settings or logins in it.
/// `XDG_RUNTIME_DIR` is none: the hub needs it to reach the user's systemd.
const USER_FOLDERS: [&str; 4] = [
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
];

/// The variable that names where a program built for coverage writes.
const PROFILE: &str = "LLVM_PROFILE_FILE";

/// A temporary hub home owned by a throwaway `test-<8 hex>` instance,
/// holding its `instance.json`. The folder is removed on drop.
#[derive(Debug)]
pub struct TestHome {
    dir: TempDir,
    instance: Instance,
    roots: UserRoots,
    eawfd: PathBuf,
    has_worker: bool,
}

impl TestHome {
    /// Creates the home and writes its install record. The home runs the
    /// `eawfd` that [`crate::binary::eawfd`] finds or builds.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`crate::binary::eawfd`], and the operating
    /// system error when the folder or the record cannot be written.
    pub fn new() -> io::Result<Self> {
        Self::made(&crate::binary::eawfd()?, false)
    }

    /// Creates a home whose hub starts workers, as an install of eawf has
    /// one: the built `eawfd`, `eawf` and jail relay side by side, a worker
    /// bundle, an SDK folder and a made-up Claude token. The fake worker
    /// stands in for Node.js, so it is what each Claude Run starts. The hub
    /// sees no home folder, login or setting of the operator.
    ///
    /// # Errors
    ///
    /// As [`TestHome::new`], and the errors of [`crate::binary::sibling`].
    pub fn with_worker() -> io::Result<Self> {
        let eawfd = crate::binary::eawfd()?;
        let beside = eawfd.parent().unwrap_or(Path::new("")).to_path_buf();
        let built = |name: &str| crate::binary::sibling(name, &beside);
        let (eawf, worker) = (built("eawf")?, built("fake-worker")?);
        let home = Self::made(&eawfd, true)?;
        let bin = home.bin();
        place(&eawfd, &bin.join(executable("eawfd")))?;
        place(&eawf, &bin.join(executable("eawf")))?;
        if cfg!(target_os = "linux") {
            place(&built("eawf-jail-relay")?, &bin.join("eawf-jail-relay"))?;
        }
        place(&worker, &home.node().join(executable("node")))?;

        let lock = json!({
            "name": "worker-claude",
            "lockfileVersion": 3,
            "packages": {"node_modules/@anthropic-ai/claude-agent-sdk": {"version": SDK}},
        })
        .to_string();
        let bundle = bin.join("worker-claude");
        write(&bundle.join("package-lock.json"), &lock)?;
        write(&bundle.join("worker-claude.mjs"), "")?;
        let sdk = user_in(home.path()).claude_sdk_root().join(SDK);
        write(&sdk.join("package-lock.json"), &lock)?;
        let package = format!("claude-agent-sdk-{}", platform());
        let packages = sdk.join("node_modules").join("@anthropic-ai");
        write(&packages.join(package).join(executable("claude")), "")?;

        write(&home.roots.config.join("config.toml"), USER_LAYER)?;
        write(&home.roots.claude_token, "made-up-token")?;
        Ok(home)
    }

    /// Creates a home for the built `eawfd`; one that `has_worker` runs the
    /// copy in its own [`TestHome::bin`].
    fn made(eawfd: &Path, has_worker: bool) -> io::Result<Self> {
        let instance = Instance::parse(&format!("test-{:08x}", random_bits() >> 32))
            .map_err(io::Error::other)?;
        let mut dir = tempfile::Builder::new().prefix("eawf-test-").tempdir()?;
        if cfg!(unix) && !socket_fits(dir.path())? {
            dir = tempfile::Builder::new()
                .prefix("eawf-test-")
                .tempdir_in(SHORT_ROOT)?;
        }
        let roots = roots_in(dir.path(), &instance);
        fs::create_dir_all(&roots.hub_home)?;
        fs::create_dir_all(operator_in(dir.path()))?;
        let eawfd = if has_worker {
            bin_in(dir.path()).join(executable("eawfd"))
        } else {
            eawfd.to_path_buf()
        };
        let bin_dir = eawfd.parent().map(Path::to_path_buf).unwrap_or_default();
        let record = json!({
            "instance": instance.as_str(),
            "version": env!("CARGO_PKG_VERSION"),
            "bin_dir": bin_dir,
            "store_format": { "read_min": FORMAT_READ_MIN, "write": FORMAT_WRITE },
            "protocol": PROTOCOL_MAJOR,
            "installed_at": INSTALLED_AT,
        });
        let mut text = serde_json::to_string_pretty(&record).map_err(io::Error::other)?;
        text.push('\n');
        fs::write(roots.hub_home.join("instance.json"), text)?;
        Ok(Self {
            dir,
            instance,
            roots,
            eawfd,
            has_worker,
        })
    }

    /// Returns the home folder: the hub's `EAWF_HOME` on Linux and macOS,
    /// the folder holding its `LOCALAPPDATA` and `APPDATA` on Windows.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Returns the instance name, `test-<8 hex>`.
    #[must_use]
    pub fn instance(&self) -> &str {
        self.instance.as_str()
    }

    /// Returns the roots of the instance in this home. On Linux and macOS
    /// the hub home is the folder itself, with the socket and `hub.json`
    /// under `run/`; on Windows the hub home lies under the home's
    /// `LOCALAPPDATA` and the endpoint is the instance's named pipe.
    #[must_use]
    pub fn roots(&self) -> &UserRoots {
        &self.roots
    }

    /// Puts into `command` the variables that select this home's instance
    /// and roots, and returns it. On Linux and macOS that is `EAWF_HOME`,
    /// with `EAWF_INSTANCE` removed so the home's record selects the
    /// instance. On Windows, where a home set through `EAWF_HOME` gives a
    /// socket endpoint instead of the pipe the hub listens on, it is
    /// `LOCALAPPDATA`, `APPDATA` and `EAWF_INSTANCE`, with `EAWF_HOME`
    /// removed.
    ///
    /// The command also gets the empty operator home of this test home, as
    /// [`without_logins`] gives it, so a hub it runs or starts finds no login of
    /// this machine. A test that wants another home or a login sets it
    /// afterwards.
    pub fn select<'command>(&self, command: &'command mut Command) -> &'command mut Command {
        without_logins(command, &self.operator());
        command.envs(home_env(self.path()));
        if cfg!(windows) {
            command
                .env("EAWF_INSTANCE", self.instance())
                .env_remove("EAWF_HOME")
        } else {
            command.env_remove("EAWF_INSTANCE")
        }
    }

    /// The folder of the programs of a home with a worker.
    fn bin(&self) -> PathBuf {
        bin_in(self.path())
    }

    /// The folder of its stand-in for Node.js.
    fn node(&self) -> PathBuf {
        self.path().join("node")
    }

    /// The home folder of its operator.
    fn operator(&self) -> PathBuf {
        operator_in(self.path())
    }

    /// Returns the command that runs the `eawf` of a home made by
    /// [`TestHome::with_worker`] as its operator does in a plain terminal.
    #[must_use]
    pub fn eawf(&self) -> Command {
        let mut command = eawf_layout::process::command(self.bin().join(executable("eawf")));
        self.select(&mut command);
        self.as_operator(&mut command);
        command.stdin(Stdio::null());
        command
    }

    /// Gives `command` the environment of the operator of a home with a
    /// worker, and nothing of the one this process runs as.
    fn as_operator(&self, command: &mut Command) {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        if cfg!(windows) {
            // Windows programs need much of what is set there.
            command.env_remove("EAWF_ROOT");
        } else {
            command.env_clear();
            self.select(command);
            let kept = KEPT.map(|name| (name, std::env::var_os(name)));
            command.envs(
                kept.into_iter()
                    .filter_map(|(name, value)| Some((name, value?))),
            );
        }
        let system = if cfg!(windows) {
            inherited
        } else {
            "/usr/bin:/bin".into()
        };
        let folders = [self.node()]
            .into_iter()
            .chain(std::env::split_paths(&system));
        if let Ok(path) = std::env::join_paths(folders) {
            command.env("PATH", path);
        }
        if let Some(Ok(profile)) = std::env::var_os(PROFILE).map(std::path::absolute) {
            command.env(PROFILE, profile);
        }
        command.env("GIT_CONFIG_NOSYSTEM", "1");
    }

    /// Returns the command that starts `eawfd hub run --foreground` in this
    /// home, selected as [`TestHome::select`] does, which hides every login of
    /// this machine. The hub keeps the `PATH`, where it finds git and Node.js,
    /// and the variables of the user's systemd. It has standard output
    /// discarded and standard error inherited.
    #[must_use]
    pub fn eawfd(&self) -> Command {
        let mut command = Command::new(&self.eawfd);
        self.select(&mut command);
        if self.has_worker {
            self.as_operator(&mut command);
        }
        command
            .args(["hub", "run", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        command
    }

    /// Returns what the hub of this home says about the Runs of the repository
    /// at `repo` that it has not ended: what each of them waits for, and the
    /// memory and the Run limit it decides on. A test that waited in vain for
    /// a worker prints it.
    ///
    /// # Errors
    ///
    /// Returns the errors of connecting to the hub and of its answer, the
    /// hub's answer when it is no result, and `Unsupported` on Windows, where
    /// the testkit has no client.
    #[cfg(unix)]
    pub fn queue(&self, repo: &Path) -> io::Result<Value> {
        let eawf_layout::Endpoint::Socket(socket) = &self.roots.endpoint else {
            return Err(io::Error::other("a test home always has a socket"));
        };
        let asked = json!({ "cwd": repo });
        let mut answer =
            unix::Client::connect(socket)?.call("runtime.dispatch.queue.read", &asked)?;
        match answer["result"].take() {
            view if view["admission"].is_object() => Ok(view),
            refused => Err(io::Error::other(format!("{refused} {answer}"))),
        }
    }

    /// See the function of the same name for Linux and macOS.
    ///
    /// # Errors
    ///
    /// Returns `Unsupported`.
    #[cfg(windows)]
    pub fn queue(&self, _repo: &Path) -> io::Result<Value> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Starts the hub in this home and waits until `daemon.ping` answers
    /// ready.
    ///
    /// # Errors
    ///
    /// Returns the spawn error, or `TimedOut` when the hub exits or does
    /// not answer ready within 10 s; the process is then killed.
    #[cfg(unix)]
    pub fn spawn(self) -> io::Result<unix::Hub> {
        unix::Hub::start(self)
    }
}

/// Gives `command` the home folder `home` and takes out every variable through
/// which a hub, its workers or `eawf` could find a login, a key or a setting
/// of the user who runs the tests. Returns `command`.
///
/// Each test that starts a real hub calls this or clears the environment: a hub
/// starts the open Tasks of an ACTIVE Milestone by itself, and a login it found
/// would pay for them.
pub fn without_logins<'command>(
    command: &'command mut Command,
    home: &Path,
) -> &'command mut Command {
    for (name, _) in std::env::vars_os() {
        if is_private(&name.to_string_lossy()) {
            command.env_remove(name);
        }
    }
    command.env("HOME", home).env("USERPROFILE", home)
}

/// Whether the variable `name` leads to a login or a setting of the user, in
/// any case, as Windows reads names.
fn is_private(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    USER_FOLDERS.contains(&name.as_str()) || LOGINS.iter().any(|login| name.starts_with(login))
}

/// The variables that place the roots of a test home in `home`.
fn home_env(home: &Path) -> Vec<(&'static str, PathBuf)> {
    if cfg!(windows) {
        vec![
            ("LOCALAPPDATA", home.join("local")),
            ("APPDATA", home.join("roaming")),
        ]
    } else {
        vec![("EAWF_HOME", home.to_path_buf())]
    }
}

/// Returns the roots `eawfd` resolves for `instance` with the variables
/// of [`home_env`] for `home`.
fn roots_in(home: &Path, instance: &Instance) -> UserRoots {
    user_in(home).roots(instance)
}

/// The user that `eawfd` takes the variables of [`home_env`] for `home` for.
fn user_in(home: &Path) -> User {
    User {
        system: System::host(),
        env: Env::from_iter(home_env(home)),
        home: home.to_path_buf(),
    }
}

/// The folder of the programs of the home `home` with a worker.
fn bin_in(home: &Path) -> PathBuf {
    home.join("bin")
}

/// The home folder of the operator of the home `home`.
fn operator_in(home: &Path) -> PathBuf {
    home.join("operator")
}

/// The file name of the program `name` on this system.
fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// This system and processor as the Agent SDK names its package for them.
fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// Puts the program `built` at `to`, as a hard link where the file system has
/// one and as a copy elsewhere. A symbolic link would not do: a hub looks for
/// what it starts beside the file the link names.
///
/// # Errors
///
/// Returns the operating system error of making the folder or the copy.
fn place(built: &Path, to: &Path) -> io::Result<()> {
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::hard_link(built, to).or_else(|_| fs::copy(built, to).map(drop))
}

/// Writes `text` to `file`, whose folders it makes.
///
/// # Errors
///
/// Returns the operating system error of either.
fn write(file: &Path, text: &str) -> io::Result<()> {
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(file, text)
}

/// Whether the socket of a test home in `home` stays below eawf-layout's
/// bindable limit, measured on the canonical path: on macOS the
/// temporary folder gains `/private`, and a socket at or past the limit
/// moves to a short-root folder that a test home must not share.
///
/// # Errors
///
/// Returns the operating system error of resolving `home`, such as
/// `NotFound` when it does not exist.
fn socket_fits(home: &Path) -> io::Result<bool> {
    let socket = fs::canonicalize(home)?.join("run").join("hub.sock");
    Ok(socket.as_os_str().len() < SOCKET_PATH_LIMIT)
}

/// Returns 64 bits that differ between calls and processes: the standard
/// library seeds each `RandomState` afresh.
fn random_bits() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    if let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.write_u128(since.as_nanos());
    }
    hasher.finish()
}

#[cfg(unix)]
mod unix {
    use std::io::{self, BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::Child;
    use std::thread;
    use std::time::{Duration, Instant};

    use eawf_layout::Endpoint;
    use serde_json::{Value, json};

    use super::TestHome;

    /// How long [`Hub::start`] waits for the hub to answer ready.
    const READY_WAIT: Duration = Duration::from_secs(10);

    /// The pause between two connection attempts while the hub starts.
    const READY_POLL: Duration = Duration::from_millis(5);

    /// How long a client waits for one answer before failing the test.
    const ANSWER_WAIT: Duration = Duration::from_secs(10);

    /// A running `eawfd` in a [`TestHome`]. Dropping it kills the process
    /// and then removes the home.
    #[derive(Debug)]
    pub struct Hub {
        child: Child,
        home: TestHome,
    }

    impl Hub {
        /// Starts a hub in a fresh [`TestHome`]; see [`TestHome::spawn`].
        ///
        /// # Errors
        ///
        /// Returns the errors of [`TestHome::new`] and [`TestHome::spawn`].
        pub fn spawn() -> io::Result<Self> {
            TestHome::new()?.spawn()
        }

        pub(super) fn start(home: TestHome) -> io::Result<Self> {
            let child = home.eawfd().spawn()?;
            let mut hub = Self { child, home };
            hub.wait_ready()?;
            Ok(hub)
        }

        /// Returns the home the hub runs in.
        #[must_use]
        pub fn home(&self) -> &TestHome {
            &self.home
        }

        /// Returns the hub's process id.
        #[must_use]
        pub fn pid(&self) -> u32 {
            self.child.id()
        }

        /// Opens a new connection to the hub.
        ///
        /// # Errors
        ///
        /// Returns the operating system error of the connect.
        pub fn client(&self) -> io::Result<Client> {
            Client::connect(self.socket()?)
        }

        fn socket(&self) -> io::Result<&Path> {
            match &self.home.roots().endpoint {
                Endpoint::Socket(path) => Ok(path),
                Endpoint::Pipe(_) => Err(io::Error::other("a test home always has a socket")),
            }
        }

        fn wait_ready(&mut self) -> io::Result<()> {
            let deadline = Instant::now() + READY_WAIT;
            while Instant::now() < deadline {
                if let Some(status) = self.child.try_wait()? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("eawfd exited with {status} before answering"),
                    ));
                }
                if let Ok(mut client) = self.client()
                    && let Ok(answer) = client.call("daemon.ping", &json!({}))
                    && answer["result"]["state"] == "ready"
                {
                    return Ok(());
                }
                thread::sleep(READY_POLL);
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "eawfd did not answer ready within 10 s",
            ))
        }
    }

    impl Drop for Hub {
        fn drop(&mut self) {
            // The process may have exited already; either way it is gone
            // once wait returns.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// A blocking JSON-RPC client on one connection to the hub socket.
    #[derive(Debug)]
    pub struct Client {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
        next_id: u64,
    }

    impl Client {
        /// Connects to the socket at `path`.
        ///
        /// # Errors
        ///
        /// Returns an error of kind `PermissionDenied` wrapping the
        /// [`eawf_layout::SocketFolderError`] when `path` lies in a
        /// short-root folder not private to this user, before or after
        /// the connect, and the operating system error of the connect.
        pub fn connect(path: &Path) -> io::Result<Self> {
            let writer = eawf_layout::connect_socket(path).map_err(|error| match error {
                eawf_layout::SocketConnectError::Folder(folder) => {
                    io::Error::new(io::ErrorKind::PermissionDenied, folder)
                }
                eawf_layout::SocketConnectError::Connect(error) => error,
            })?;
            writer.set_read_timeout(Some(ANSWER_WAIT))?;
            Ok(Self {
                reader: BufReader::new(writer.try_clone()?),
                writer,
                next_id: 1,
            })
        }

        /// Sends one request with a fresh numeric id and returns the whole
        /// answer object, `result` or `error` alike.
        ///
        /// # Errors
        ///
        /// Returns the errors of [`Client::send`].
        pub fn call(&mut self, method: &str, params: &Value) -> io::Result<Value> {
            let id = self.next_id;
            self.next_id += 1;
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            self.send(request.to_string().as_bytes())
        }

        /// Sends `frame` as one line, as given, and returns the next answer
        /// line parsed as JSON.
        ///
        /// # Errors
        ///
        /// Returns the operating system error of the write or read,
        /// `UnexpectedEof` when the hub closes the connection first, and
        /// `InvalidData` when the answer is not JSON.
        pub fn send(&mut self, frame: &[u8]) -> io::Result<Value> {
            self.writer.write_all(frame)?;
            self.writer.write_all(b"\n")?;
            self.read_answer()
        }

        fn read_answer(&mut self) -> io::Result<Value> {
            let mut line = String::new();
            if self.reader.read_line(&mut line)? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the hub closed the connection",
                ));
            }
            serde_json::from_str(&line)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        }
    }
}

#[cfg(unix)]
pub use unix::{Client, Hub};

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use eawf_layout::SOCKET_PATH_LIMIT;

    use super::{is_private, socket_fits};

    /// The bytes `/run/hub.sock` adds to a home's path.
    const SOCKET_SUFFIX: usize = "/run/hub.sock".len();

    /// Creates a folder in `base` whose canonical socket path is `len`
    /// bytes long.
    fn home_of_socket_len(base: &Path, len: usize) -> Result<PathBuf, Box<dyn Error>> {
        let base = fs::canonicalize(base)?;
        let name_len = len
            .checked_sub(base.as_os_str().len() + 1 + SOCKET_SUFFIX)
            .ok_or("the temporary folder is too deep")?;
        let home = base.join("h".repeat(name_len));
        fs::create_dir(&home)?;
        Ok(home)
    }

    #[test]
    fn hides_each_login_and_setting_of_the_user_and_keeps_what_a_hub_needs() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "CLAUDECODE",
            "CODEX_HOME",
            "Codex_Home",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ] {
            assert!(is_private(name), "{name}");
        }
        for name in ["PATH", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            assert!(!is_private(name), "{name}");
        }
    }

    #[test]
    fn test_home_socket_check_keeps_a_home_one_byte_short_of_the_limit()
    -> Result<(), Box<dyn Error>> {
        let base = tempfile::tempdir()?;
        let home = home_of_socket_len(base.path(), SOCKET_PATH_LIMIT - 1)?;

        assert!(socket_fits(&home)?);
        Ok(())
    }

    #[test]
    fn test_home_socket_check_moves_a_home_at_the_limit() -> Result<(), Box<dyn Error>> {
        let base = tempfile::tempdir()?;
        let home = home_of_socket_len(base.path(), SOCKET_PATH_LIMIT)?;

        assert!(!socket_fits(&home)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_home_socket_check_measures_the_canonical_path_behind_a_short_link()
    -> Result<(), Box<dyn Error>> {
        let base = tempfile::tempdir()?;
        let home = home_of_socket_len(base.path(), SOCKET_PATH_LIMIT)?;
        let link = base.path().join("l");
        std::os::unix::fs::symlink(&home, &link)?;
        assert!(link.join("run/hub.sock").as_os_str().len() < SOCKET_PATH_LIMIT);

        assert!(!socket_fits(&link)?);
        Ok(())
    }

    #[test]
    fn test_home_socket_check_fails_for_a_missing_home() -> Result<(), Box<dyn Error>> {
        let base = tempfile::tempdir()?;

        let error = socket_fits(&base.path().join("missing")).err();

        assert_eq!(
            error.map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
