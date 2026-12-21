//! The named-pipe listener of the hub on Windows, and the client end.
//!
//! The first instance is created as the pipe's first, so a second hub, or
//! anyone who created the machine-wide name before, fails to bind: that
//! failure is the single-instance check. The listener keeps two instances
//! waiting, so a client arriving while one is being replaced still finds
//! one. Every peer's user SID is read after accept and checked above the
//! byte stream, as on the Unix socket.
#![cfg(windows)]

use std::io;
use std::os::windows::io::AsHandle as _;
use std::time::{Duration, Instant};

use eawf_platform::pipe::{ForeignOwner, check_owner};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
};

use super::{Listener, PeerIdentity};

/// How long [`bind`] waits for an instance of a pipe it found taken, to
/// read that pipe's owner.
const OWNER_PROBE_WAIT: Duration = Duration::from_secs(2);

/// The hub's bound pipe: two server instances waiting for a client.
#[derive(Debug)]
pub struct PipeListener {
    name: String,
    waiting: [NamedPipeServer; 2],
}

/// Why [`bind`] could not take the pipe.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// The pipe exists and the hub's own user owns it: another hub of the
    /// instance runs, so this one exits 0.
    #[error("hub pipe {name} is already served by a hub of this user")]
    Running {
        /// The full pipe name.
        name: String,
    },
    /// Another user created the pipe first; the hub logs the owner and
    /// exits 5.
    #[error("hub pipe {name} was created first by another user ({owner})")]
    Squatted {
        /// The full pipe name.
        name: String,
        /// The SID that owns the pipe.
        owner: String,
    },
    /// The system refused the pipe for another reason, or the owner of a
    /// taken pipe could not be read.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Why [`connect`] gives up.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The pipe belongs to another user; nothing was sent to it.
    #[error(transparent)]
    ForeignOwner(#[from] ForeignOwner),
    /// The pipe cannot be opened or its owner read: `NotFound` when no hub
    /// runs, a timeout when no instance freed up before the deadline.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Binds the hub pipe `name`, such as `\\.\pipe\eawf-hub-<SID>`, owned by
/// and open to the user `own_sid` only.
///
/// The descriptor is set on the first instance right after it is created,
/// because Tokio creates a pipe with a descriptor only through a raw
/// pointer, which only the platform crate may handle. A client that opens
/// the pipe in that moment is still refused by the SID check after accept.
///
/// Must be called inside a Tokio runtime.
///
/// # Errors
///
/// Returns [`BindError::Running`] or [`BindError::Squatted`] when the
/// name is taken, by the owner the taken pipe reports, and
/// [`BindError::Io`] when the pipe cannot be created or protected, or a
/// taken pipe's owner cannot be read.
pub async fn bind(name: &str, own_sid: &str) -> Result<PipeListener, BindError> {
    let first = match server_options()
        .first_pipe_instance(true)
        .write_dac(true)
        .write_owner(true)
        .create(name)
    {
        Ok(first) => first,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(taken(name, own_sid, error).await);
        }
        Err(error) => return Err(error.into()),
    };
    eawf_platform::pipe::protect(first.as_handle(), own_sid)?;
    let spare = server_options().create(name)?;
    Ok(PipeListener {
        name: name.to_owned(),
        waiting: [first, spare],
    })
}

/// Tells who holds the pipe `name` whose first instance was refused with
/// `refusal`, by opening it as a client and reading its owner.
async fn taken(name: &str, own_sid: &str, refusal: io::Error) -> BindError {
    let owner = match open(name, Instant::now() + OWNER_PROBE_WAIT).await {
        Ok(opened) => eawf_platform::sid::object_owner_sid(opened.pipe.as_handle()),
        Err(error) => Err(error),
    };
    match owner {
        Ok(owner) => match check_owner(name, &owner, own_sid) {
            Ok(()) => BindError::Running {
                name: name.to_owned(),
            },
            Err(foreign) => BindError::Squatted {
                name: foreign.name,
                owner: foreign.owner,
            },
        },
        Err(error) => {
            tracing::warn!(%error, pipe = name, "the owner of the taken pipe is unreadable");
            BindError::Io(refusal)
        }
    }
}

/// The options every server instance shares: byte mode, so the stream
/// reads like a Unix socket, and remote clients refused.
fn server_options() -> ServerOptions {
    let mut options = ServerOptions::new();
    options
        .pipe_mode(PipeMode::Byte)
        .reject_remote_clients(true);
    options
}

impl Listener for PipeListener {
    type Stream = NamedPipeServer;

    async fn accept(&mut self) -> io::Result<(NamedPipeServer, PeerIdentity)> {
        let [left, right] = &self.waiting;
        let (index, connected) = tokio::select! {
            connected = left.connect() => (0, connected),
            connected = right.connect() => (1, connected),
        };
        // Replaced even when the connect failed, so a broken instance is
        // closed rather than awaited again.
        let next = server_options().create(&self.name)?;
        let stream = std::mem::replace(&mut self.waiting[index], next);
        connected?;
        let sid = eawf_platform::pipe::client_user_sid(stream.as_handle())?;
        Ok((stream, PeerIdentity::Sid(sid)))
    }
}

/// Connects to the hub pipe `name` as the user `own_sid`, waiting for a
/// free instance until `deadline`, and checks the pipe's owner before
/// anything is sent.
///
/// Must be called inside a Tokio runtime.
///
/// # Errors
///
/// Returns [`ConnectError::ForeignOwner`] when another user owns the pipe
/// and [`ConnectError::Io`] when it cannot be opened or its owner read.
pub async fn connect(
    name: &str,
    own_sid: &str,
    deadline: Instant,
) -> Result<NamedPipeClient, ConnectError> {
    let opened = open(name, deadline).await?;
    let owner = eawf_platform::sid::object_owner_sid(opened.pipe.as_handle())?;
    check_owner(name, &owner, own_sid)?;
    match opened.refusal {
        None => Ok(opened.pipe),
        Some(refusal) => Err(refusal.into()),
    }
}

/// A client end of a pipe, opened to read and write when the pipe allows,
/// else to read only.
struct Opened {
    pipe: NamedPipeClient,
    /// Why the pipe refused reading and writing; the read-only end serves
    /// only to read the owner.
    refusal: Option<io::Error>,
}

/// Opens the pipe `name` as a client, retrying while every instance is
/// busy until `deadline`. A pipe that refuses reading and writing, as one
/// another user created with the default descriptor does, is opened to
/// read only so its owner can still be named.
async fn open(name: &str, deadline: Instant) -> io::Result<Opened> {
    match open_waiting(name, deadline, true).await {
        Ok(pipe) => Ok(Opened {
            pipe,
            refusal: None,
        }),
        Err(refusal) if refusal.kind() == io::ErrorKind::PermissionDenied => {
            let pipe = open_waiting(name, deadline, false).await?;
            Ok(Opened {
                pipe,
                refusal: Some(refusal),
            })
        }
        Err(error) => Err(error),
    }
}

/// Opens `name` with or without write access, waiting with
/// `WaitNamedPipe` on the blocking pool while the pipe is busy.
async fn open_waiting(name: &str, deadline: Instant, write: bool) -> io::Result<NamedPipeClient> {
    loop {
        let busy = match ClientOptions::new().write(write).open(name) {
            Ok(pipe) => return Ok(pipe),
            Err(error) if eawf_platform::pipe::is_busy(&error) => error,
            Err(error) => return Err(error),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(busy);
        }
        let waited_name = name.to_owned();
        tokio::task::spawn_blocking(move || eawf_platform::pipe::wait(&waited_name, left))
            .await
            .map_err(io::Error::other)??;
    }
}
