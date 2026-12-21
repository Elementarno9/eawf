//! Socket activation: a real `eawfd` started with a listening socket on
//! descriptor 3, as systemd passes one, serves it when `LISTEN_PID` names
//! the hub and binds its own endpoint otherwise. The descriptor goes to
//! the child as its standard input, and `sh` moves it to 3 and sets
//! `LISTEN_PID` to its own pid before exec, which the hub keeps.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::Endpoint;
use eawf_testkit::{Client, TestHome};
use serde_json::json;

type TestResult = Result<(), Box<dyn Error>>;

/// How long a test waits for the hub to serve.
const SERVE_WAIT: Duration = Duration::from_secs(10);

/// The pause between two checks while the hub starts.
const POLL: Duration = Duration::from_millis(5);

/// Moves standard input to descriptor 3, sets the systemd variables with
/// `LISTEN_PID` either this shell's pid or the value of `$1`, and execs
/// the hub command that follows, keeping the pid.
const ACTIVATE: &str = r#"pid=$1; shift
if [ "$pid" = self ]; then pid=$$; fi
LISTEN_PID=$pid LISTEN_FDS=1
export LISTEN_PID LISTEN_FDS
exec "$@" 3<&0 0</dev/null"#;

/// A spawned hub, killed on drop.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // The process may have exited already; either way it is gone once
        // wait returns.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    /// Fails when the hub has exited.
    fn alive(&mut self) -> io::Result<()> {
        match self.0.try_wait()? {
            Some(status) => Err(io::Error::other(format!("eawfd exited with {status}"))),
            None => Ok(()),
        }
    }
}

/// Returns the socket path of the home's instance.
fn socket(home: &TestHome) -> io::Result<&Path> {
    match &home.roots().endpoint {
        Endpoint::Socket(path) => Ok(path),
        Endpoint::Pipe(_) => Err(io::Error::other("a test home always has a socket")),
    }
}

/// Binds a listening socket at the instance's socket path, as the
/// manager's socket unit does, and returns it with the file's inode.
fn manager_socket(home: &TestHome) -> io::Result<(OwnedFd, u64)> {
    let path = socket(home)?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(path)?;
    let inode = fs::metadata(path)?.ino();
    Ok((OwnedFd::from(listener), inode))
}

/// Starts the home's `eawfd` with `socket` on descriptor 3 and
/// `LISTEN_PID` set to `listen_pid`, `self` meaning the hub's own pid.
fn spawn_activated(home: &TestHome, socket: OwnedFd, listen_pid: &str) -> io::Result<Running> {
    let hub = home.eawfd();
    let mut command = Command::new("sh");
    command
        .args(["-c", ACTIVATE, "sh", listen_pid])
        .arg(hub.get_program())
        .args(hub.get_args())
        .stdin(Stdio::from(socket))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for (name, value) in hub.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command.spawn().map(Running)
}

/// Pings the hub at `path` and returns the state it reports.
fn ping(path: &Path) -> io::Result<String> {
    let answer = Client::connect(path)?.call("daemon.ping", &json!({}))?;
    Ok(answer["result"]["state"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

#[test]
fn socket_activation_serves_the_inherited_socket_and_binds_none() -> TestResult {
    let home = TestHome::new()?;
    let (socket_fd, inode) = manager_socket(&home)?;
    let mut hub = spawn_activated(&home, socket_fd, "self")?;
    let path = socket(&home)?;
    // A connection waits in the inherited socket's backlog until the hub
    // accepts it, so the first ping already proves the hub serves it.
    assert_eq!(ping(path)?, "ready");
    hub.alive()?;
    assert_eq!(
        fs::metadata(path)?.ino(),
        inode,
        "the hub replaced the manager's socket with one of its own"
    );
    Ok(())
}

#[test]
fn socket_activation_binds_its_own_endpoint_when_listen_pid_names_another_process() -> TestResult {
    let home = TestHome::new()?;
    let (socket_fd, inode) = manager_socket(&home)?;
    let mut hub = spawn_activated(&home, socket_fd, "1")?;
    let path = socket(&home)?;
    // Until the hub binds, the path still leads to the passed socket that
    // nobody accepts on; wait for the file to change before pinging.
    let deadline = Instant::now() + SERVE_WAIT;
    while fs::metadata(path).map(|meta| meta.ino()).ok() == Some(inode) {
        hub.alive()?;
        if Instant::now() > deadline {
            return Err("the hub did not bind its own socket within 10 s".into());
        }
        thread::sleep(POLL);
    }
    let deadline = Instant::now() + SERVE_WAIT;
    loop {
        hub.alive()?;
        match ping(path) {
            Ok(state) => {
                assert_eq!(state, "ready");
                return Ok(());
            }
            Err(error) if Instant::now() > deadline => return Err(error.into()),
            Err(_) => thread::sleep(POLL),
        }
    }
}
