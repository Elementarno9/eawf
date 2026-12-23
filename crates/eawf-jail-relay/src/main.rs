//! The in-jail relay. Inside the jail's empty network namespace it listens
//! on a loopback address and forwards each connection to the Run's proxy
//! socket, the one route out of the jail.
//!
//! Usage: `eawf-jail-relay <proxy-socket> <listen-address>`, for example
//! the Run's `proxy.sock` and `127.0.0.1:3128`, or the same followed by
//! `-- <program> [args...]`. The relay writes nothing to standard output.
//! It exits 2 on a usage error and 1, with one line on standard error,
//! when it cannot listen.
//!
//! Alone, it also exits 1 when a connection to the proxy socket fails: a
//! proxy that closed its socket ends the relay, so the jail is never left
//! with a listener that leads nowhere. Wrapped around a program, it
//! listens first, then starts the program with its own standard streams
//! and exits with the program's status, 128 plus the signal for a program
//! a signal ended, or 1 when the program cannot start; a failed connection
//! to the proxy socket then stops only the listener, and the program runs
//! on to its own end. On any system but Linux the jail has no relay and
//! the binary exits 2.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use linux::{Arguments, arguments, run_program, serve};

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let Some(Arguments {
        socket,
        listen,
        program,
    }) = arguments(std::env::args_os().skip(1))
    else {
        eprintln!(
            "usage: eawf-jail-relay <proxy-socket> <listen-address> [-- <program> [args...]]"
        );
        return ExitCode::from(2);
    };
    let listener = match std::net::TcpListener::bind(listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("eawf-jail-relay: cannot listen on {listen}: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(program) = program {
        return run_program(listener, socket, &program);
    }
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
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};
    use std::thread;
    use std::time::Duration;

    /// How long the accept loop waits after a failed accept, so a full
    /// file table does not spin it.
    const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

    /// The exit status of a program a signal ended is this plus the
    /// signal, as a shell reports it.
    const SIGNAL_BASE: i32 = 128;

    /// The separator before the program the relay starts.
    const SEPARATOR: &str = "--";

    /// The command line after the program name.
    pub struct Arguments {
        /// The proxy socket every connection is forwarded to.
        pub socket: PathBuf,
        /// The address the relay listens on.
        pub listen: SocketAddr,
        /// The program and its arguments, when the relay wraps one.
        pub program: Option<Vec<OsString>>,
    }

    /// Reads the command line after the program name: the proxy socket
    /// path and a socket address to listen on, then nothing or `--` and a
    /// program with its arguments.
    ///
    /// Returns `None` when the socket or the address is missing, the
    /// address does not parse, a third argument is not `--`, or `--` has
    /// no program after it.
    pub fn arguments(mut args: impl Iterator<Item = OsString>) -> Option<Arguments> {
        let (Some(socket), Some(listen)) = (args.next(), args.next()) else {
            return None;
        };
        let listen = listen.to_str()?.parse().ok()?;
        let program = match args.next() {
            None => None,
            Some(separator) if separator == SEPARATOR => {
                let program: Vec<OsString> = args.collect();
                if program.is_empty() {
                    return None;
                }
                Some(program)
            }
            Some(_) => return None,
        };
        Some(Arguments {
            socket: PathBuf::from(socket),
            listen,
            program,
        })
    }

    /// Serves `listener` to `socket` on a thread of its own while
    /// `program` runs with the relay's standard streams, which carry the
    /// worker protocol, so the relay itself writes to none but standard
    /// error.
    ///
    /// Returns the program's exit status, 128 plus the signal when a
    /// signal ended it, or 1 when it cannot start.
    pub fn run_program(listener: TcpListener, socket: PathBuf, program: &[OsString]) -> ExitCode {
        let Some((name, args)) = program.split_first() else {
            return ExitCode::FAILURE;
        };
        let served = thread::Builder::new().spawn(move || {
            let error = serve(&listener, &socket);
            // The listener closes as this thread ends, so a later client is
            // refused rather than left waiting for a proxy that is gone.
            eprintln!(
                "eawf-jail-relay: proxy socket {} closed: {error}",
                socket.display()
            );
        });
        if let Err(error) = served {
            eprintln!("eawf-jail-relay: cannot start the listener: {error}");
            return ExitCode::FAILURE;
        }
        let status = match Command::new(name).args(args).status() {
            Ok(status) => status,
            Err(error) => {
                eprintln!(
                    "eawf-jail-relay: cannot start {}: {error}",
                    name.to_string_lossy()
                );
                return ExitCode::FAILURE;
            }
        };
        let code = status
            .code()
            .or_else(|| status.signal().map(|signal| SIGNAL_BASE + signal))
            .unwrap_or(1);
        ExitCode::from(u8::try_from(code).unwrap_or(1))
    }

    /// Accepts connections on `listener` and pipes each one to a new
    /// connection to the Unix socket at `socket`, one thread per
    /// direction.
    ///
    /// Returns the connect error of the first connection the socket
    /// refuses, whose client is closed; it never returns otherwise.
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
