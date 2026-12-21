//! The hub's Unix socket as the service manager hands it over, or bound
//! by the hub when no manager passed one. Under systemd or launchd the
//! manager owns the socket file and starts the hub on its first
//! connection, so the hub must serve that socket rather than replace it.
#![cfg(unix)]

use std::io;
use std::path::Path;

use tokio::net::{UnixListener, UnixStream};

use super::unix::{self, SocketListener};
use super::{Listener, PeerIdentity};

/// The listener `eawfd` serves on a Unix system.
#[derive(Debug)]
pub enum HubSocket {
    /// The socket the service manager passed. Its file belongs to the
    /// manager, which keeps listening after the hub exits, so dropping
    /// this leaves the file in place.
    Inherited(UnixListener),
    /// The socket the hub bound itself, removed again on drop.
    Bound(SocketListener),
}

/// Takes the listening socket the service manager passed, else binds the
/// hub socket at `path` as [`unix::bind`] does.
///
/// Call it once, while holding the hub's single-instance claim, inside a
/// Tokio runtime.
///
/// # Errors
///
/// Returns an error of kind `Other` wrapping the platform's activation
/// error when the passed socket cannot be served, such as a descriptor
/// that is not a listening Unix socket, and the errors of [`unix::bind`]
/// when none was passed.
pub fn listen(path: &Path) -> io::Result<HubSocket> {
    match eawf_platform::activation::take_listener().map_err(io::Error::other)? {
        Some(fd) => {
            let listener = std::os::unix::net::UnixListener::from(fd);
            listener.set_nonblocking(true)?;
            tracing::info!("serving the socket the service manager passed");
            Ok(HubSocket::Inherited(UnixListener::from_std(listener)?))
        }
        None => unix::bind(path).map(HubSocket::Bound),
    }
}

impl Listener for HubSocket {
    type Stream = UnixStream;

    async fn accept(&mut self) -> io::Result<(UnixStream, PeerIdentity)> {
        match self {
            Self::Inherited(listener) => {
                let (stream, _) = listener.accept().await?;
                let uid = stream.peer_cred()?.uid();
                Ok((stream, PeerIdentity::Uid(uid)))
            }
            Self::Bound(listener) => listener.accept().await,
        }
    }
}
