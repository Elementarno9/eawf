//! The listening side of the proxy: one endpoint per Run, one thread per
//! connection, and a tunnel that copies bytes and never reads them.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(target_os = "linux")]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eawf_hook::rules::RuleId;
use eawf_model::run::RunBinding;

use crate::activity::Activity;
use crate::policy::{JailPolicy, Profile};
use crate::provider::Provider;
use crate::proxy::host::{Host, is_local_address};
use crate::proxy::rules::{
    EgressDecision, EgressRules, Grants, HostClass, ResearchQuota, Verdict, malformed,
};
use crate::refusal::{Refusal, RefusalError};

/// The longest request head the proxy reads before it refuses the
/// request; a `CONNECT` head is a few hundred bytes.
const MAX_HEAD_BYTES: u64 = 8 * 1024;

/// How long a client may take to send its request head, so a silent
/// connection cannot hold a thread.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the accept loop waits after a failed accept, so a full file
/// table does not spin it.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// The record every boundary decision of the proxy reaches. The hub's
/// implementation writes the Run's `sandbox_decision` row; a refusal it
/// cannot write blocks the Run's report from sealing, which is the hub's
/// concern, so recording returns nothing.
pub trait DecisionSink: Send + Sync {
    /// Records one decision, before the client sees its answer.
    fn record(&self, decision: EgressDecision);
}

/// Decides the hosts a rule sends to review. The hub's implementation
/// starts a reviewer Run, or answers from an earlier verdict.
pub trait HostReview: Send + Sync {
    /// Decides `decision`, the refusal of `host` under
    /// [`RuleId::EgressReviewDomain`], and returns what holds in its place:
    /// an allow, or the refusal the client gets, which is recorded already.
    /// Blocks the calling connection's thread until then.
    fn review(&self, host: &Host, decision: EgressDecision) -> EgressDecision;
}

/// Resolves a host name or address on a port to the addresses to try, in
/// order.
pub type Resolve = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

/// The system resolver, the [`Resolve`] every Run's proxy uses.
///
/// # Errors
///
/// Returns the resolver's error when the name does not resolve.
pub fn system_resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((name, port).to_socket_addrs()?.collect())
}

/// Where an allowed tunnel goes.
#[derive(Debug, Clone, Copy)]
pub enum Dial {
    /// The requested host and port, resolved by this resolver, which is
    /// [`system_resolve`] for a Run. An address in class `local` is
    /// skipped, so a public name that resolves only to private, loopback
    /// or metadata addresses is refused as local.
    System(Resolve),
    /// One fixed address whatever host was allowed: the self-test's
    /// loopback upstream.
    Fixed(SocketAddr),
}

/// Where a Run's proxy listens, outside the jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A Unix socket, on Linux; the relay inside the Run's network
    /// namespace connects to it.
    #[cfg(target_os = "linux")]
    Socket(PathBuf),
    /// A loopback port the operating system assigned, on macOS and
    /// Windows.
    #[cfg(not(target_os = "linux"))]
    Loopback(SocketAddr),
}

impl Endpoint {
    /// Opens one client connection to the endpoint.
    ///
    /// # Errors
    ///
    /// Returns the connect error.
    pub fn connect(&self) -> io::Result<Stream> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Socket(path) => UnixStream::connect(path),
            #[cfg(not(target_os = "linux"))]
            Self::Loopback(address) => TcpStream::connect(address),
        }
    }
}

/// One connection to an endpoint: a Unix socket connection on Linux.
#[cfg(target_os = "linux")]
pub type Stream = UnixStream;

/// One connection to an endpoint: a loopback TCP connection on macOS and
/// Windows.
#[cfg(not(target_os = "linux"))]
pub type Stream = TcpStream;

#[cfg(target_os = "linux")]
type Listener = UnixListener;

#[cfg(not(target_os = "linux"))]
type Listener = TcpListener;

/// What one Run's proxy decides with and reports to.
pub struct RunEgress {
    /// The rules compiled from the Run's policy.
    pub rules: EgressRules,
    /// The hub's grants for the Run.
    pub grants: Arc<dyn Grants>,
    /// The research quota of the Run's job, shared by every Run of the
    /// job; a Run with no job has its own.
    pub quota: Arc<ResearchQuota>,
    /// The Run's decision record.
    pub sink: Arc<dyn DecisionSink>,
    /// Decides the hosts a rule sends to review; `None` for a gate and a
    /// reviewer Run, which ask nobody, so the rule's refusal stands.
    pub review: Option<Arc<dyn HostReview>>,
    /// Where allowed tunnels go.
    pub dial: Dial,
}

/// A bound proxy endpoint, not yet serving.
pub struct Proxy {
    listener: Listener,
    endpoint: Endpoint,
}

impl Proxy {
    /// Binds the endpoint of one Run: on Linux the Unix socket at
    /// `socket`, which must not exist; on macOS and Windows a loopback
    /// port the operating system assigns, so no port has to be free in
    /// advance, and `socket` is unused.
    ///
    /// # Errors
    ///
    /// Returns the bind error.
    pub fn bind(socket: &Path) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let listener = UnixListener::bind(socket)?;
            Ok(Self {
                listener,
                endpoint: Endpoint::Socket(socket.to_owned()),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = socket;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let endpoint = Endpoint::Loopback(listener.local_addr()?);
            Ok(Self { listener, endpoint })
        }
    }

    /// Returns where the proxy listens.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Starts serving on a thread of its own, one more thread per
    /// connection. The proxy serves until the returned handle stops it or
    /// is dropped.
    ///
    /// # Errors
    ///
    /// Returns the error of starting the thread.
    pub fn serve(self, egress: RunEgress) -> io::Result<ProxyHandle> {
        let stopped = Arc::new(AtomicBool::new(false));
        let endpoint = self.endpoint.clone();
        let flag = Arc::clone(&stopped);
        let egress = Arc::new(egress);
        let listener = self.listener;
        let thread = thread::Builder::new()
            .name("eawf-egress-proxy".to_owned())
            .spawn(move || accept_loop(&listener, &flag, &egress))?;
        Ok(ProxyHandle {
            endpoint,
            stopped,
            thread: Some(thread),
        })
    }
}

/// A serving proxy. Stopping it ends the accept loop and removes a Unix
/// socket; open tunnels end when their client closes, which the end of
/// the Run's process tree does.
pub struct ProxyHandle {
    endpoint: Endpoint,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    /// Returns where the proxy listens.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Stops accepting connections and waits for the accept loop to end.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.stopped.store(true, Ordering::SeqCst);
        // The accept loop blocks in accept; one connection wakes it to
        // see the flag. A failed connect means the listener is gone.
        if self.endpoint.connect().is_ok() {
            let _ = thread.join();
        }
        #[cfg(target_os = "linux")]
        {
            let Endpoint::Socket(path) = &self.endpoint;
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.shut();
    }
}

fn accept_loop(listener: &Listener, stopped: &AtomicBool, egress: &Arc<RunEgress>) {
    loop {
        let accepted = listener.accept().map(|(client, _)| client);
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        match accepted {
            Ok(client) => {
                let egress = Arc::clone(egress);
                let spawned = thread::Builder::new()
                    .name("eawf-egress-connection".to_owned())
                    .spawn(move || {
                        let _ = handle(client, &egress);
                    });
                // A thread that does not start drops its connection, so
                // the client sees it close; nothing was decided.
                drop(spawned);
            }
            Err(_) => thread::sleep(ACCEPT_BACKOFF),
        }
    }
}

/// The parsed request line of a `CONNECT`.
struct Target {
    host: String,
    port: Option<u16>,
}

fn handle(client: Stream, egress: &RunEgress) -> io::Result<()> {
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut reader = BufReader::new(client.try_clone()?);
    let mut writer = client;
    let target = read_head(&mut reader)?;
    let decided = match &target {
        Some(Target {
            host,
            port: Some(port),
        }) => match Host::parse(host) {
            Some(canonical) => decide(egress, &canonical, *port),
            None => malformed(host, Some(*port)).map(Decided::unrecorded),
        },
        Some(Target { host, port: None }) => malformed(host, None).map(Decided::unrecorded),
        None => malformed("", None).map(Decided::unrecorded),
    };
    let Ok(Decided { decision, recorded }) = decided else {
        return writer
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\n");
    };
    let (decision, upstream) = match (&decision.verdict, decision.port) {
        (Verdict::Allow(_), Some(port)) => match dial(egress.dial, &decision.host, port) {
            Ok(upstream) => (decision, Some(upstream)),
            Err(DialError::Local) => (refuse_resolved_local(decision)?, None),
            Err(DialError::Unreachable) => {
                egress.sink.record(decision);
                return writer.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
            }
        },
        _ => (decision, None),
    };
    let reply = match &decision.verdict {
        Verdict::Allow(_) => b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec(),
        Verdict::Deny(refusal) => denial(refusal, &decision.host).into_bytes(),
    };
    if !recorded {
        egress.sink.record(decision);
    }
    writer.write_all(&reply)?;
    let Some(upstream) = upstream else {
        return writer.shutdown(Shutdown::Write);
    };
    writer.set_read_timeout(None)?;
    tunnel(reader, writer, upstream)
}

/// A decision, and whether its row is written already.
struct Decided {
    decision: EgressDecision,
    recorded: bool,
}

impl Decided {
    const fn unrecorded(decision: EgressDecision) -> Self {
        Self {
            decision,
            recorded: false,
        }
    }
}

/// Decides a `CONNECT` to `host` on `port` by the rules of `egress`, and by
/// its reviewer when the rules send the host there.
///
/// # Errors
///
/// As [`EgressRules::decide`].
fn decide(egress: &RunEgress, host: &Host, port: u16) -> Result<Decided, RefusalError> {
    let decision = egress
        .rules
        .decide(host, port, egress.grants.as_ref(), &egress.quota)?;
    Ok(match (&egress.review, &decision.verdict) {
        (Some(reviewer), Verdict::Deny(refusal))
            if refusal.rule_id == RuleId::EgressReviewDomain =>
        {
            let decision = reviewer.review(host, decision);
            Decided {
                recorded: matches!(decision.verdict, Verdict::Deny(_)),
                decision,
            }
        }
        _ => Decided::unrecorded(decision),
    })
}

/// Reads the request head and returns the target of a `CONNECT`, or
/// `None` when the head is not one.
fn read_head(reader: &mut BufReader<Stream>) -> io::Result<Option<Target>> {
    let mut head = Vec::new();
    let mut limited = reader.by_ref().take(MAX_HEAD_BYTES);
    loop {
        let before = head.len();
        limited.read_until(b'\n', &mut head)?;
        let line = &head[before..];
        if line.is_empty() || !line.ends_with(b"\n") {
            return Ok(None);
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let first = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let Ok(first) = std::str::from_utf8(first) else {
        return Ok(None);
    };
    let mut words = first.trim_end_matches(['\r', '\n']).split(' ');
    let (Some("CONNECT"), Some(authority), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Ok(None);
    };
    if !version.starts_with("HTTP/1.") {
        return Ok(None);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port.parse::<u16>().ok()),
        _ => (authority, None),
    };
    Ok(Some(Target {
        host: host.to_owned(),
        port: port.filter(|port| *port != 0),
    }))
}

/// Why an allowed tunnel has no upstream.
enum DialError {
    /// Every address the name resolved to is in class `local`.
    Local,
    /// The name did not resolve or no address accepted the connection.
    Unreachable,
}

fn dial(dial: Dial, host: &str, port: u16) -> Result<TcpStream, DialError> {
    match dial {
        Dial::Fixed(address) => TcpStream::connect(address).map_err(|_| DialError::Unreachable),
        Dial::System(resolve) => {
            let name = host.trim_start_matches('[').trim_end_matches(']');
            let resolved = resolve(name, port).map_err(|_| DialError::Unreachable)?;
            let public: Vec<SocketAddr> = resolved
                .iter()
                .copied()
                .filter(|address| !is_local_address(address.ip()))
                .collect();
            if public.is_empty() && !resolved.is_empty() {
                return Err(DialError::Local);
            }
            TcpStream::connect(&public[..]).map_err(|_| DialError::Unreachable)
        }
    }
}

fn refuse_resolved_local(decision: EgressDecision) -> io::Result<EgressDecision> {
    let refusal = Refusal::new(
        RuleId::EgressLocal,
        "the host resolves only to local, private, link-local or metadata addresses, class local",
    )
    .map_err(io::Error::other)?;
    Ok(EgressDecision {
        target_class: Some(HostClass::Local),
        verdict: Verdict::Deny(refusal),
        reviewed_by: None,
        ..decision
    })
}

/// Returns the 403 reply of a refusal. Its header carries the row and the
/// host; the host is canonical or escaped, so it holds no line break.
fn denial(refusal: &Refusal, host: &str) -> String {
    format!(
        "HTTP/1.1 403 Forbidden\r\nX-Eawf-Denial: {} host={host}\r\nContent-Length: 0\r\n\
         Connection: close\r\n\r\n",
        refusal.rule_id.row().id
    )
}

/// Copies bytes both ways until each side has closed its half. The bytes
/// are never parsed: TLS runs end to end between the Run and the host.
fn tunnel(
    from_client: BufReader<Stream>,
    to_client: Stream,
    upstream: TcpStream,
) -> io::Result<()> {
    let mut from_upstream = upstream.try_clone()?;
    let mut to_upstream = upstream;
    let mut from_client = from_client;
    let outbound = thread::Builder::new()
        .name("eawf-egress-tunnel".to_owned())
        .spawn(move || {
            let _ = io::copy(&mut from_client, &mut to_upstream);
            let _ = to_upstream.shutdown(Shutdown::Write);
        })?;
    let mut to_client = to_client;
    let _ = io::copy(&mut from_upstream, &mut to_client);
    let _ = to_client.shutdown(Shutdown::Write);
    let _ = outbound.join();
    Ok(())
}

/// Which direction of the self-test failed.
#[derive(Debug, thiserror::Error)]
pub enum SelfTestError {
    /// The test could not set itself up: no upstream, endpoint or thread.
    #[error("the proxy self-test could not start: {0}")]
    Setup(#[source] io::Error),
    /// The allowed `CONNECT` did not tunnel bytes both ways.
    #[error("the allowed CONNECT did not tunnel: {0}")]
    Allowed(String),
    /// The refused `CONNECT` did not get its 403 and denial header.
    #[error("the refused CONNECT was not refused: {0}")]
    Refused(String),
}

/// The host the self-test's allowed `CONNECT` names, a provider host.
const SELF_TEST_ALLOWED: &str = "api.anthropic.com";

/// The host the self-test's refused `CONNECT` names, in no open class.
const SELF_TEST_REFUSED: &str = "example.org";

/// Proves a proxy endpoint can be created and used: one allowed `CONNECT`
/// tunnels a round trip to a loopback upstream, and one refused `CONNECT`
/// gets 403 with its `X-Eawf-Denial` header. `scratch` is a directory
/// the Unix socket is bound in on Linux. The rules are those of a Claude
/// helper Run, which opens the provider class alone.
///
/// # Errors
///
/// Returns the [`SelfTestError`] naming the failing direction.
pub fn self_test(scratch: &Path) -> Result<(), SelfTestError> {
    let policy = JailPolicy::compile(Profile::Standard, Activity::None, &RunBinding::Helper);
    let rules = EgressRules::new(&policy, Provider::Claude, None);
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(SelfTestError::Setup)?;
    let upstream_address = upstream.local_addr().map_err(SelfTestError::Setup)?;
    let echo = thread::Builder::new()
        .name("eawf-egress-self-test".to_owned())
        .spawn(move || -> io::Result<()> {
            let (mut stream, _) = upstream.accept()?;
            let mut byte = [0_u8; 4];
            stream.read_exact(&mut byte)?;
            stream.write_all(&byte)
        })
        .map_err(SelfTestError::Setup)?;
    let socket = scratch.join("proxy-self-test.sock");
    let _ = std::fs::remove_file(&socket);
    let proxy = Proxy::bind(&socket).map_err(SelfTestError::Setup)?;
    let handle = proxy
        .serve(RunEgress {
            rules,
            grants: Arc::new(NoGrants),
            quota: Arc::default(),
            sink: Arc::new(Discard),
            review: None,
            dial: Dial::Fixed(upstream_address),
        })
        .map_err(SelfTestError::Setup)?;
    let allowed = round_trip(handle.endpoint(), SELF_TEST_ALLOWED);
    let refused = refused_reply(handle.endpoint(), SELF_TEST_REFUSED);
    handle.stop();
    let _ = echo.join();
    allowed.map_err(SelfTestError::Allowed)?;
    refused.map_err(SelfTestError::Refused)
}

fn round_trip(endpoint: &Endpoint, host: &str) -> Result<(), String> {
    let mut client = endpoint.connect().map_err(|error| error.to_string())?;
    let _ = client.set_read_timeout(Some(HEAD_TIMEOUT));
    write!(
        client,
        "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n"
    )
    .map_err(|error| error.to_string())?;
    let expected = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    let mut reply = vec![0_u8; expected.len()];
    client
        .read_exact(&mut reply)
        .map_err(|error| error.to_string())?;
    if reply != expected {
        return Err(format!("reply {:?}", String::from_utf8_lossy(&reply)));
    }
    client
        .write_all(b"ping")
        .map_err(|error| error.to_string())?;
    let mut echoed = [0_u8; 4];
    client
        .read_exact(&mut echoed)
        .map_err(|error| error.to_string())?;
    if &echoed != b"ping" {
        return Err(format!("echoed {echoed:?}"));
    }
    Ok(())
}

fn refused_reply(endpoint: &Endpoint, host: &str) -> Result<(), String> {
    let mut client = endpoint.connect().map_err(|error| error.to_string())?;
    let _ = client.set_read_timeout(Some(HEAD_TIMEOUT));
    write!(
        client,
        "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n"
    )
    .map_err(|error| error.to_string())?;
    let mut reply = String::new();
    client
        .read_to_string(&mut reply)
        .map_err(|error| error.to_string())?;
    let header = format!("\r\nX-Eawf-Denial: egress.default_deny host={host}\r\n");
    if reply.starts_with("HTTP/1.1 403 ") && reply.contains(&header) {
        Ok(())
    } else {
        Err(format!("reply {reply:?}"))
    }
}

/// The self-test's grants: none.
struct NoGrants;

impl Grants for NoGrants {
    fn is_granted(&self, _host: &Host, _port: u16) -> bool {
        false
    }
}

/// The self-test's decision record: the doctor is not a Run, so its
/// decisions are not recorded.
struct Discard;

impl DecisionSink for Discard {
    fn record(&self, _decision: EgressDecision) {}
}
