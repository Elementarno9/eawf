//! The in-jail relay. Inside the jail's empty network namespace it listens
//! on a loopback address and forwards each connection to the Run's proxy
//! socket, the one route out of the jail.
//!
//! Usage: `eawf-jail-relay <proxy-socket> <listen-address>`, for example
//! the Run's `proxy.sock` and `127.0.0.1:3128`. The relay writes nothing to
//! standard output. It exits 2 on a usage error and 1, with one line on
//! standard error, when it cannot listen or when a connection to the proxy
//! socket fails: a proxy that closed its socket ends the relay, so the jail
//! is never left with a listener that leads nowhere. On any system but
//! Linux the jail has no relay and the binary exits 2.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use linux::{arguments, serve};

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let Some((socket, listen)) = arguments(std::env::args_os().skip(1)) else {
        eprintln!("usage: eawf-jail-relay <proxy-socket> <listen-address>");
        return ExitCode::from(2);
    };
    let listener = match std::net::TcpListener::bind(listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("eawf-jail-relay: cannot listen on {listen}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let error = serve(&listener, &socket);
    eprintln!(
        "eawf-jail-relay: proxy socket {} closed: {error}",
        socket.display()
    );
    ExitCode::FAILURE
}

/// The jail has a relay on Linux only; elsewhere the worker reaches the
/// proxy's loopback port directly.
#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("eawf-jail-relay: Linux only");
    ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::io;
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::Duration;

    /// How long the accept loop waits after a failed accept, so a full
    /// file table does not spin it.
    const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

    /// Reads the command line after the program name: exactly the proxy
    /// socket path and a socket address to listen on.
    ///
    /// Returns `None` when the count is wrong or the address does not
    /// parse.
    pub fn arguments(mut args: impl Iterator<Item = OsString>) -> Option<(PathBuf, SocketAddr)> {
        let (Some(socket), Some(listen), None) = (args.next(), args.next(), args.next()) else {
            return None;
        };
        let listen = listen.to_str()?.parse().ok()?;
        Some((PathBuf::from(socket), listen))
    }

    /// Accepts connections on `listener` and pipes each one to a new
    /// connection to the Unix socket at `socket`, one thread per
    /// direction.
    ///
    /// Returns the connect error of the first connection the socket
    /// refuses; it never returns otherwise.
    pub fn serve(listener: &TcpListener, socket: &Path) -> io::Error {
        loop {
            let Ok((client, _)) = listener.accept() else {
                thread::sleep(ACCEPT_BACKOFF);
                continue;
            };
            let proxy = match UnixStream::connect(socket) {
                Ok(proxy) => proxy,
                Err(error) => return error,
            };
            // A thread the task limit refuses drops both ends, which the
            // client sees as a closed connection.
            drop(thread::Builder::new().spawn(move || pipe(client, proxy)));
        }
    }

    /// Copies bytes both ways until each side has closed its sending
    /// half, passing each close on as a half close so a request still in
    /// flight one way survives the other side finishing.
    fn pipe(client: TcpStream, proxy: UnixStream) {
        let (Ok(mut from_client), Ok(mut to_proxy)) = (client.try_clone(), proxy.try_clone())
        else {
            return;
        };
        let upstream = thread::Builder::new().spawn(move || {
            let _ = io::copy(&mut from_client, &mut to_proxy);
            let _ = to_proxy.shutdown(Shutdown::Write);
        });
        if upstream.is_err() {
            return;
        }
        let (mut from_proxy, mut to_client) = (proxy, client);
        let _ = io::copy(&mut from_proxy, &mut to_client);
        let _ = to_client.shutdown(Shutdown::Write);
    }
}
