//! The relay binary: a connection to its listener reaches the proxy
//! socket's peer byte for byte both ways, and a proxy that closed its
//! socket ends the relay; wrapped around a program, the relay listens
//! before the program starts, outlives a closed proxy socket and exits
//! with the program's status.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long any one step may take before the test fails instead of
/// hanging.
const STEP: Duration = Duration::from_secs(5);

#[test]
fn relay_forwards_to_socket() -> io::Result<()> {
    let folder = Folder::new()?;
    let socket = folder.0.join("proxy.sock");
    let proxy = UnixListener::bind(&socket)?;
    let port = free_port()?;
    let mut relay = Relay::start(&socket, port)?;
    let mut client = relay.connect(port)?;
    client.set_read_timeout(Some(STEP))?;

    // Every byte value, longer than one socket buffer read.
    let request: Vec<u8> = (0..=255_u8).cycle().take(64 * 1024).collect();
    let answer: Vec<u8> = request.iter().rev().copied().collect();
    let (mut peer, _) = proxy.accept()?;
    peer.set_read_timeout(Some(STEP))?;
    let sent = answer.clone();
    let peer = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut received = Vec::new();
        peer.read_to_end(&mut received)?;
        peer.write_all(&sent)?;
        // The socket peer closes: the client must see the end.
        drop(peer);
        Ok(received)
    });
    client.write_all(&request)?;
    client.shutdown(Shutdown::Write)?;
    let mut returned = Vec::new();
    client.read_to_end(&mut returned)?;
    let received = peer
        .join()
        .map_err(|_| io::Error::other("the peer thread panicked"))??;
    assert!(received == request, "the peer got other bytes than sent");
    assert!(returned == answer, "the client got other bytes than sent");

    // The proxy closes its socket: the next connection ends the relay.
    drop(proxy);
    let mut late = TcpStream::connect(("127.0.0.1", port))?;
    late.set_read_timeout(Some(STEP))?;
    let status = relay.wait()?;
    assert_eq!(status.code(), Some(1), "{status}");
    let mut rest = Vec::new();
    late.read_to_end(&mut rest)?;
    assert!(rest.is_empty(), "the late client got {} bytes", rest.len());
    Ok(())
}

#[test]
fn relay_wrap_listens_before_the_worker_starts_and_exits_with_its_status() -> io::Result<()> {
    let folder = Folder::new()?;
    let socket = folder.0.join("proxy.sock");
    let proxy = UnixListener::bind(&socket)?;
    let port = free_port()?;
    // The program's first connect must succeed: the relay listens before
    // it starts the program. Its reply goes to the inherited output.
    let script = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port} || exit 90
printf ping >&3
read -r -N 4 reply <&3 || exit 91
printf '%s\\n' \"$reply\"
exit 7"
    );
    let peer = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut peer = accept_within(&proxy)?;
        peer.set_read_timeout(Some(STEP))?;
        let mut received = [0_u8; 4];
        peer.read_exact(&mut received)?;
        peer.write_all(b"pong")?;
        Ok(received.to_vec())
    });
    let output = wrapped(&socket, port, &["bash", "-c", &script])?;
    let received = peer
        .join()
        .map_err(|_| io::Error::other("the peer thread panicked"))??;
    assert_eq!(
        received, b"ping",
        "the program's bytes reach the proxy socket"
    );
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        output.stdout, b"pong\n",
        "only the program writes to the standard output"
    );

    // A program a signal ends: the relay exits 128 plus the signal.
    let output = wrapped(&socket, free_port()?, &["bash", "-c", "kill -TERM $$"])?;
    assert_eq!(output.status.code(), Some(128 + 15), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    Ok(())
}

#[test]
fn relay_wrap_keeps_the_worker_after_the_proxy_socket_closes() -> io::Result<()> {
    let folder = Folder::new()?;
    let socket = folder.0.join("proxy.sock");
    // The proxy closed its socket before the program's first connection.
    drop(UnixListener::bind(&socket)?);
    let port = free_port()?;
    // The first client is closed; the listener then goes, so a later
    // connect is refused, and the program goes on to its own exit.
    let script = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port} || exit 90
if read -r -N 1 byte <&3; then exit 91; fi
exec 3>&-
for attempt in $(seq 100); do
  (exec 4<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null || exit 5
  sleep 0.05
done
exit 92"
    );
    let output = wrapped(&socket, port, &["bash", "-c", &script])?;
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    Ok(())
}

#[test]
fn relay_wrap_refuses_a_separator_with_no_program() -> io::Result<()> {
    let folder = Folder::new()?;
    let socket = folder.0.join("proxy.sock");
    let listen = format!("127.0.0.1:{}", free_port()?);
    for args in [
        vec![socket.as_os_str(), listen.as_ref(), "--".as_ref()],
        vec![socket.as_os_str(), listen.as_ref(), "true".as_ref()],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_eawf-jail-relay"))
            .args(&args)
            .stdin(Stdio::null())
            .output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    Ok(())
}

/// Accepts one connection on `listener` within one step, so a relay that
/// never connects fails the test instead of hanging it.
fn accept_within(listener: &UnixListener) -> io::Result<UnixStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + STEP;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Runs the relay at `socket` on `port` wrapped around `program`, to its
/// exit, with its standard output captured.
fn wrapped(socket: &Path, port: u16, program: &[&str]) -> io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_eawf-jail-relay"))
        .arg(socket)
        .arg(format!("127.0.0.1:{port}"))
        .arg("--")
        .args(program)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
}

/// A loopback port free a moment ago, for the relay to listen on.
fn free_port() -> io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

/// A running relay, killed on drop.
struct Relay(Child);

impl Relay {
    fn start(socket: &Path, port: u16) -> io::Result<Self> {
        let child = Command::new(env!("CARGO_BIN_EXE_eawf-jail-relay"))
            .arg(socket)
            .arg(format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        Ok(Self(child))
    }

    /// Connects to the relay's listener once it listens; fails when the
    /// relay exits first or does not listen within one step.
    fn connect(&mut self, port: u16) -> io::Result<TcpStream> {
        let deadline = Instant::now() + STEP;
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => return Ok(stream),
                Err(error) if Instant::now() > deadline => return Err(error),
                Err(_) => {}
            }
            if let Some(status) = self.0.try_wait()? {
                return Err(io::Error::other(format!("the relay exited: {status}")));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits up to one step for the relay to exit.
    fn wait(&mut self) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + STEP;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() > deadline {
                return Err(io::Error::other("the relay is still running"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // Already gone when the test saw it exit.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A folder of its own under the test target's temporary folder, whose
/// short path keeps the socket path within the Unix limit; removed on
/// drop.
struct Folder(PathBuf);

impl Folder {
    fn new() -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .subsec_nanos();
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("relay-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
