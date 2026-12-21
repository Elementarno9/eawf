//! The temporary home of a test instance, the `eawfd` process spawned in
//! it, and a blocking JSON-RPC client for its socket.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Endpoint, Env, Instance, System, User, UserRoots};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use serde_json::json;
use tempfile::TempDir;

/// The longest socket path a test home may give; past it the home moves to
/// [`SHORT_ROOT`]. Below the 104 bytes of macOS `sun_path` with a margin.
const SOCKET_PATH_MAX: usize = 100;

/// The short root a test home falls back to when the temporary folder is
/// too deep for a socket path.
const SHORT_ROOT: &str = "/tmp";

/// The protocol major the install record of a test home names; equal to
/// the major of the hub's protocol constant.
const PROTOCOL_MAJOR: u32 = 1;

/// The install time a test home records. Nothing compares it: a test home
/// is installed once and never upgraded.
const INSTALLED_AT: &str = "2026-01-01T00:00:00Z";

/// A temporary hub home owned by a throwaway `test-<8 hex>` instance,
/// holding its `instance.json`. The folder is removed on drop.
#[derive(Debug)]
pub struct TestHome {
    dir: TempDir,
    instance: Instance,
    roots: UserRoots,
    eawfd: PathBuf,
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
        let eawfd = crate::binary::eawfd()?;
        let instance = Instance::parse(&format!("test-{:08x}", random_bits() >> 32))
            .map_err(io::Error::other)?;
        let mut dir = tempfile::Builder::new().prefix("eawf-test-").tempdir()?;
        let mut roots = roots_in(dir.path(), &instance);
        if socket_len(&roots) > SOCKET_PATH_MAX {
            dir = tempfile::Builder::new()
                .prefix("eawf-test-")
                .tempdir_in(SHORT_ROOT)?;
            roots = roots_in(dir.path(), &instance);
        }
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
        })
    }

    /// Returns the home folder, the hub's `EAWF_HOME`.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Returns the instance name, `test-<8 hex>`.
    #[must_use]
    pub fn instance(&self) -> &str {
        self.instance.as_str()
    }

    /// Returns the roots of the instance in this home: the socket and
    /// `hub.json` under `run/`, the hub home being the folder itself.
    #[must_use]
    pub fn roots(&self) -> &UserRoots {
        &self.roots
    }

    /// Returns the command that starts `eawfd hub run --foreground` in this
    /// home, with standard output discarded and standard error inherited.
    /// `EAWF_INSTANCE` is removed so the home's record selects the
    /// instance.
    #[must_use]
    pub fn eawfd(&self) -> Command {
        let mut command = Command::new(&self.eawfd);
        command
            .args(["hub", "run", "--foreground"])
            .env("EAWF_HOME", self.path())
            .env_remove("EAWF_INSTANCE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        command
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

/// Returns the roots `eawfd` resolves for `instance` with `EAWF_HOME` set
/// to `home`.
fn roots_in(home: &Path, instance: &Instance) -> UserRoots {
    User {
        system: System::host(),
        env: Env::from_iter([("EAWF_HOME", home)]),
        home: home.to_path_buf(),
    }
    .roots(instance)
}

/// The length in bytes of the roots' socket path; 0 for a named pipe.
fn socket_len(roots: &UserRoots) -> usize {
    match &roots.endpoint {
        Endpoint::Socket(path) => path.as_os_str().len(),
        Endpoint::Pipe(_) => 0,
    }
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
