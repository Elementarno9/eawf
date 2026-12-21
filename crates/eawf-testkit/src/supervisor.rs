//! A supervisor for cold-hub tests that holds the socket and starts
//! `eawfd` on the first connection.
//!
//! It stands in for the systemd socket unit and the launchd `Sockets`
//! entry: it binds the hub socket of a [`TestHome`] while no hub runs, and
//! the first connection starts `eawfd` with that listening socket as
//! descriptor 3, `LISTEN_FDS=1` and `LISTEN_PID` set to the hub's pid, as
//! socket activation passes it. The supervisor accepted that first
//! connection to learn of it, so it relays it to the hub once the hub
//! answers ping, whether the hub serves the passed socket or binds its own.

use std::fs::DirBuilder;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eawf_layout::Endpoint;
use serde_json::json;

use crate::TestHome;

/// The shell step between the supervisor and `eawfd`: it moves the
/// listening socket from standard input to descriptor 3 and sets
/// `LISTEN_PID` to its own pid, which `exec` hands to `eawfd`. The
/// standard library places a child's descriptors 0 to 2 only, and a
/// `pre_exec` hook is confined to the platform crate.
const ACTIVATE: &str =
    r#"LISTEN_PID=$$ LISTEN_FDS=1; export LISTEN_PID LISTEN_FDS; exec "$0" "$@" 3<&0 0</dev/null"#;

/// How long the supervisor waits for a started hub to answer ping.
const READY_WAIT: Duration = Duration::from_secs(10);

/// How long one ping attempt waits for its answer. A connection made
/// before the hub serves sits unanswered in a socket backlog, so the
/// supervisor gives up on it and connects again; each attempt it gives up
/// leaves a closed client in that backlog, so the wait is long enough
/// that a hub slowed by a loaded runner answers before the backlog fills
/// with them.
const ATTEMPT_WAIT: Duration = Duration::from_millis(100);

/// The pause between two ping attempts.
const ATTEMPT_PAUSE: Duration = Duration::from_millis(1);

/// The mode of the socket folder, as `eawfd` creates it.
const SOCKET_FOLDER_MODE: u32 = 0o700;

/// A socket-activation supervisor over a [`TestHome`]. Dropping it stops
/// the hub it started and then removes the home.
#[derive(Debug)]
pub struct Supervisor {
    shared: Arc<Shared>,
    acceptor: Option<JoinHandle<()>>,
    socket: PathBuf,
    home: TestHome,
}

/// What the acceptor thread and the supervisor share.
#[derive(Debug, Default)]
struct Shared {
    hub: Mutex<Option<Child>>,
    stopping: AtomicBool,
}

impl Shared {
    fn hub(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.hub.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Kills the hub when one runs; it may have exited already.
    fn stop_hub(&self) {
        if let Some(mut child) = self.hub().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Supervisor {
    /// Creates a [`TestHome`], binds its socket and waits on a thread for
    /// the first connection, which starts the hub.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`TestHome::new`], and the operating system
    /// error when the socket folder cannot be created or the socket cannot
    /// be bound.
    pub fn start() -> io::Result<Self> {
        let home = TestHome::new()?;
        let socket = match &home.roots().endpoint {
            Endpoint::Socket(path) => path.clone(),
            Endpoint::Pipe(_) => return Err(io::Error::other("a test home always has a socket")),
        };
        if let Some(folder) = socket.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(SOCKET_FOLDER_MODE)
                .create(folder)?;
        }
        let listener = UnixListener::bind(&socket)?;
        let shared = Arc::new(Shared::default());
        let acceptor = thread::spawn({
            let shared = Arc::clone(&shared);
            let eawfd = home.eawfd();
            let socket = socket.clone();
            move || {
                if let Err(error) = serve_first(listener, &eawfd, &socket, &shared) {
                    eprintln!("eawf-testkit supervisor: {error}");
                }
            }
        });
        Ok(Self {
            shared,
            acceptor: Some(acceptor),
            socket,
            home,
        })
    }

    /// Returns the home the hub runs in.
    #[must_use]
    pub fn home(&self) -> &TestHome {
        &self.home
    }

    /// Returns the pid of the hub the first connection started; `None`
    /// before that connection.
    #[must_use]
    pub fn hub_pid(&self) -> Option<u32> {
        self.shared.hub().as_ref().map(Child::id)
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.stop_hub();
        if let Some(acceptor) = self.acceptor.take() {
            if !acceptor.is_finished() {
                // Wakes an acceptor still waiting for its first connection;
                // it sees the stop and starts nothing.
                let _ = UnixStream::connect(&self.socket);
            }
            let _ = acceptor.join();
        }
        // A hub stored while the stop was being set.
        self.shared.stop_hub();
    }
}

/// Accepts the first connection, starts the hub on `listener` and relays
/// that connection to the hub once it answers.
fn serve_first(
    listener: UnixListener,
    eawfd: &Command,
    socket: &Path,
    shared: &Shared,
) -> io::Result<()> {
    let (client, _) = listener.accept()?;
    if shared.stopping() {
        return Ok(());
    }
    let child = activated(eawfd, listener).spawn()?;
    *shared.hub() = Some(child);
    if shared.stopping() {
        return Ok(());
    }
    let hub = answering(socket, shared)?;
    relay(client, hub)
}

/// The command that runs `eawfd` as configured in `eawfd`, its program,
/// arguments and environment, with `listener` as descriptor 3 and the
/// activation variables set.
fn activated(eawfd: &Command, listener: UnixListener) -> Command {
    let mut command = eawf_layout::process::command("/bin/sh");
    command
        .arg("-c")
        .arg(ACTIVATE)
        .arg(eawfd.get_program())
        .args(eawfd.get_args());
    for (name, value) in eawfd.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
        .stdin(Stdio::from(OwnedFd::from(listener)))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    command
}

/// Connects to `socket` until a connection answers ping, and returns that
/// connection.
fn answering(socket: &Path, shared: &Shared) -> io::Result<UnixStream> {
    let deadline = Instant::now() + READY_WAIT;
    let mut frame =
        json!({ "jsonrpc": "2.0", "id": 0, "method": "daemon.ping", "params": {} }).to_string();
    frame.push('\n');
    while Instant::now() < deadline && !shared.stopping() {
        if let Ok(stream) = UnixStream::connect(socket)
            && pinged(&stream, frame.as_bytes()).is_ok()
        {
            stream.set_read_timeout(None)?;
            return Ok(stream);
        }
        thread::sleep(ATTEMPT_PAUSE);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the started hub did not answer ping within 10 s",
    ))
}

/// Sends `frame` on `stream` and reads one answer line within
/// [`ATTEMPT_WAIT`].
fn pinged(stream: &UnixStream, frame: &[u8]) -> io::Result<()> {
    stream.set_read_timeout(Some(ATTEMPT_WAIT))?;
    (&*stream).write_all(frame)?;
    let mut answer = String::new();
    // One byte at a time, so no byte after the answer line is consumed.
    let mut reader = BufReader::with_capacity(1, stream);
    if reader.read_line(&mut answer)? == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}

/// Copies bytes both ways between `client` and `hub` until either closes.
fn relay(client: UnixStream, hub: UnixStream) -> io::Result<()> {
    let mut upstream = (client.try_clone()?, hub.try_clone()?);
    thread::spawn(move || {
        let _ = io::copy(&mut upstream.0, &mut upstream.1);
        let _ = upstream.1.shutdown(Shutdown::Write);
    });
    let (mut hub, mut client) = (hub, client);
    let _ = io::copy(&mut hub, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    Ok(())
}
