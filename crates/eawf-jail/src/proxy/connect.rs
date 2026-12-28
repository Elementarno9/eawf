//! How the proxy connects to an allowed host: address by address, for a
//! limited time.

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Opens a connection to an address, and gives up after a time, which is
/// never zero.
pub(super) type Open = fn(&SocketAddr, Duration) -> io::Result<TcpStream>;

/// Connects to one of a host's addresses. Its limits end with the
/// connection attempt: a tunnel that opened has none.
#[derive(Debug, Clone, Copy)]
pub(super) struct Connector {
    /// Tries one address.
    pub(super) open: Open,
    /// The longest one address may take, so a dead one leaves time for the
    /// next.
    pub(super) each: Duration,
    /// The longest all addresses may take together. The name lookup is not
    /// part of it, as the system resolver cannot be interrupted.
    pub(super) total: Duration,
}

impl Connector {
    /// What every Run's proxy connects with. Without its limits a dead
    /// address holds the client as long as the operating system waits, which
    /// can be minutes.
    pub(super) const SYSTEM: Self = Self {
        open: TcpStream::connect_timeout,
        each: Duration::from_secs(10),
        total: Duration::from_secs(30),
    };

    /// Tries `addresses` in order and returns the first connection; `None`
    /// when no address answered in time, or there is none. An address gets
    /// no more than what is left of the total.
    pub(super) fn connect(&self, addresses: &[SocketAddr]) -> Option<TcpStream> {
        let started = Instant::now();
        for address in addresses {
            let left = self.total.saturating_sub(started.elapsed());
            if left.is_zero() {
                return None;
            }
            if let Ok(stream) = (self.open)(address, self.each.min(left)) {
                return Some(stream);
            }
        }
        None
    }
}
