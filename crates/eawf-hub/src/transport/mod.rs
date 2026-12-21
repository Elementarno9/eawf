//! The hub transport: one listener interface over the Unix socket and the
//! Windows named pipe, so framing, routing and the owner check are written
//! once above the byte stream.

pub mod activated;
pub mod pipe;
#[cfg(unix)]
pub mod unix;

use std::fmt;
use std::future::Future;
use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

/// The operating system user behind one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerIdentity {
    /// A Unix user id, read from the socket's peer credentials.
    Uid(u32),
    /// A Windows user SID in string form, such as `S-1-5-21-...`.
    Sid(String),
}

impl fmt::Display for PeerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uid(uid) => write!(f, "uid {uid}"),
            Self::Sid(sid) => write!(f, "SID {sid}"),
        }
    }
}

/// A bound hub endpoint that hands out client connections.
pub trait Listener: Send + 'static {
    /// One client connection, a byte stream in both directions.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Waits for the next client and returns its stream with the identity
    /// the operating system reports for it.
    ///
    /// # Errors
    ///
    /// Returns the operating system error of a failed accept or of an
    /// unreadable peer identity; the listener stays usable.
    fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Stream, PeerIdentity)>> + Send;
}
