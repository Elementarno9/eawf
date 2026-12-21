//! The Unix domain socket listener of the hub.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};

use super::{Listener, PeerIdentity};

/// The hub's bound socket. Dropping it removes the socket file, so a clean
/// exit leaves no stale path behind.
#[derive(Debug)]
pub struct SocketListener {
    inner: UnixListener,
    path: PathBuf,
}

/// Binds the hub socket at `path`, replacing a file left there by a hub
/// that did not exit cleanly.
///
/// Call it only while holding the hub's single-instance claim: a path
/// that exists then belongs to no live hub. The folder must exist; its
/// mode, not the socket's, keeps other users out.
///
/// Must be called inside a Tokio runtime.
///
/// # Errors
///
/// Returns the operating system error when the old file cannot be removed
/// or the socket cannot be bound, for example for a path longer than the
/// platform's `sun_path`.
pub fn bind(path: &Path) -> io::Result<SocketListener> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(SocketListener {
        inner: UnixListener::bind(path)?,
        path: path.to_path_buf(),
    })
}

/// Connects to the hub socket at `path`.
///
/// # Errors
///
/// Returns the operating system error, such as `NotFound` when no socket
/// exists or `ConnectionRefused` when no hub listens on it.
pub async fn connect(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path).await
}

/// Accepts the next client of `listener` that is still connected, with
/// the user id the operating system reports for it.
///
/// macOS cannot read the credentials of a client that closed before its
/// accept and reports it as not connected; such a client is dropped and
/// the next accepted at once, as a pause per stale client would leave the
/// live clients queued behind them unanswered.
///
/// # Errors
///
/// Returns the operating system error of a failed accept or of any other
/// unreadable peer credential; the listener stays usable.
pub(super) async fn accept_connected(
    listener: &UnixListener,
) -> io::Result<(UnixStream, PeerIdentity)> {
    loop {
        let (stream, _) = listener.accept().await?;
        match stream.peer_cred() {
            Ok(credential) => return Ok((stream, PeerIdentity::Uid(credential.uid()))),
            Err(error) if error.kind() == io::ErrorKind::NotConnected => {}
            Err(error) => return Err(error),
        }
    }
}

impl Listener for SocketListener {
    type Stream = UnixStream;

    async fn accept(&mut self) -> io::Result<(UnixStream, PeerIdentity)> {
        accept_connected(&self.inner).await
    }
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        // Best effort: a missing file is the state wanted, and a file that
        // cannot be removed is replaced by the next bind.
        let _ = fs::remove_file(&self.path);
    }
}
