//! The listening side of the proxy: one endpoint per Run, one thread per
//! connection, and a tunnel that copies bytes and never reads them.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(target_os = "linux")]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use std::os::windows::io::AsSocket as _;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eawf_hook::rules::RuleId;
use eawf_model::run::RunBinding;

use crate::activity::Activity;
use crate::policy::{JailPolicy, Profile};
use crate::provider::Provider;
use crate::proxy::connect::Connector;
use crate::proxy::host::{Host, is_local_address};
use crate::proxy::rules::{
    EgressDecision, EgressRules, Grants, HostClass, ResearchQuota, Verdict, malformed,
};
use crate::refusal::{Refusal, RefusalError, UNRECORDED_REASON};

/// The longest request head the proxy reads before it refuses the
/// request; a `CONNECT` head is a few hundred bytes.
const MAX_HEAD_BYTES: u64 = 8 * 1024;

/// How long a client may take to send its request head, so a silent
/// connection cannot hold a thread.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the accept loop waits after a failed accept, so a full file
/// table does not spin it.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// A decision whose row was not written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the decision could not be recorded")]
pub struct NotRecorded;

/// The record every boundary decision of the proxy reaches. The hub's
/// implementation writes the Run's `sandbox_decision` row.
pub trait DecisionSink: Send + Sync {
    /// Records one decision and waits for its row, before the client sees
    /// its answer and before the proxy connects to an allowed host.
    ///
    /// # Errors
    ///
    /// Returns [`NotRecorded`] when the row was not written: an allow then
    /// opens nothing. A refusal stands all the same, and what its missing
    /// row means for the Run's report is the implementation's concern.
    fn record(&self, decision: EgressDecision) -> Result<(), NotRecorded>;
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
        self.serve_with(egress, Connector::SYSTEM)
    }

    /// [`Proxy::serve`], connecting to allowed hosts with `connector`.
    ///
    /// # Errors
    ///
    /// As [`Proxy::serve`].
    pub(super) fn serve_with(
        self,
        egress: RunEgress,
        connector: Connector,
    ) -> io::Result<ProxyHandle> {
        let connections = Arc::new(Connections::default());
        let endpoint = self.endpoint.clone();
        let open = Arc::clone(&connections);
        let egress = Arc::new(egress);
        let listener = self.listener;
        let thread = thread::Builder::new()
            .name("eawf-egress-proxy".to_owned())
            .spawn(move || accept_loop(&listener, &open, &egress, connector))?;
        Ok(ProxyHandle {
            endpoint,
            connections,
            thread: Some(thread),
        })
    }
}

/// An open connection that another thread can cut.
trait Cut: Send + Sync {
    /// Closes both directions, and ends every read and write that waits on
    /// this handle, whether or not the peer closes its end.
    fn cut(&self);
}

impl Cut for TcpStream {
    fn cut(&self) {
        let _ = self.shutdown(Shutdown::Both);
        // On Windows a shutdown leaves a read that waits already waiting.
        #[cfg(windows)]
        let _ = eawf_platform::windows::socket::cancel_waits(self.as_socket());
    }
}

#[cfg(target_os = "linux")]
impl Cut for UnixStream {
    fn cut(&self) {
        let _ = self.shutdown(Shutdown::Both);
    }
}

/// The open connections of one proxy, to its clients and to the hosts, which
/// all close when it stops.
#[derive(Default)]
struct Connections(Mutex<Open>);

/// What [`Connections`] guards.
#[derive(Default)]
struct Open {
    stopped: bool,
    next: u64,
    streams: HashMap<u64, Arc<dyn Cut>>,
}

impl Connections {
    fn lock(&self) -> MutexGuard<'_, Open> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Has `stream` cut when the proxy stops, unless the returned place is
    /// dropped before; `None` when the proxy has stopped already. Every read
    /// and write must go through this one handle, as no clone is cut.
    fn hold(self: &Arc<Self>, stream: Arc<dyn Cut>) -> Option<Held> {
        let mut open = self.lock();
        if open.stopped {
            return None;
        }
        let key = open.next;
        open.next += 1;
        open.streams.insert(key, stream);
        Some(Held {
            connections: Arc::clone(self),
            key,
        })
    }

    /// Closes every open connection, and lets no other one open.
    fn stop(&self) {
        let streams = {
            let mut open = self.lock();
            open.stopped = true;
            std::mem::take(&mut open.streams)
        };
        for stream in streams.into_values() {
            stream.cut();
        }
    }
}

/// The place of one connection in [`Connections`], given up when dropped.
struct Held {
    connections: Arc<Connections>,
    key: u64,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.connections.lock().streams.remove(&self.key);
    }
}

/// A serving proxy. Stopping it ends the accept loop, closes every open
/// connection, a tunnel at both of its ends, and removes a Unix socket.
pub struct ProxyHandle {
    endpoint: Endpoint,
    connections: Arc<Connections>,
    thread: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    /// Returns where the proxy listens.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Stops accepting connections, closes the open ones and waits for the
    /// accept loop to end. A connection that is decided or dialled just now
    /// is not waited for: its client is cut off, what is decided is still
    /// recorded, and no tunnel opens.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.connections.stop();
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

fn accept_loop(
    listener: &Listener,
    connections: &Arc<Connections>,
    egress: &Arc<RunEgress>,
    connector: Connector,
) {
    loop {
        let accepted = listener.accept().map(|(client, _)| client);
        if connections.is_stopped() {
            return;
        }
        match accepted {
            Ok(client) => {
                let client = Arc::new(client);
                let Some(held) = connections.hold(client.clone()) else {
                    return;
                };
                let egress = Arc::clone(egress);
                let spawned = thread::Builder::new()
                    .name("eawf-egress-connection".to_owned())
                    .spawn(move || {
                        let _ = handle(&client, &egress, &held.connections, connector);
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

fn handle(
    client: &Stream,
    egress: &RunEgress,
    connections: &Arc<Connections>,
    connector: Connector,
) -> io::Result<()> {
    client.set_read_timeout(Some(HEAD_TIMEOUT))?;
    let mut reader = BufReader::new(client);
    let mut writer = client;
    let target = match read_head(&mut reader)? {
        Head::Connect(target) => Some(target),
        Head::Other => None,
        // The stop cut the request off, so there is nothing to refuse.
        Head::Ended if connections.is_stopped() => return Ok(()),
        Head::Ended => None,
    };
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
    let (decision, addresses) = match (&decision.verdict, decision.port) {
        (Verdict::Allow(_), Some(port)) => match addresses(egress.dial, &decision.host, port) {
            Some(addresses) => (decision, addresses),
            None => (refuse_resolved_local(decision)?, Vec::new()),
        },
        _ => (decision, Vec::new()),
    };
    let (denied, reply) = match &decision.verdict {
        // The reply of an allow only when its row is not written.
        Verdict::Allow(rule) => (false, denial(*rule, &decision.host, UNRECORDED_REASON)),
        Verdict::Deny(refusal) => (true, denial(refusal.rule_id, &decision.host, "")),
    };
    // The row comes before the connection: an allow without one opens none.
    let recorded = recorded || egress.sink.record(decision).is_ok();
    if denied || !recorded {
        writer.write_all(reply.as_bytes())?;
        return writer.shutdown(Shutdown::Write);
    }
    let Some(upstream) = connector.connect(&addresses) else {
        return writer.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
    };
    let upstream = Arc::new(upstream);
    // Held before the client may send: a proxy that stopped during the dial
    // opens no tunnel.
    let Some(_held) = connections.hold(upstream.clone()) else {
        return Ok(());
    };
    writer.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    writer.set_read_timeout(None)?;
    tunnel(reader, &upstream)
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

/// What a client sent as its request head.
enum Head {
    /// A `CONNECT` to this target.
    Connect(Target),
    /// Anything else, or a head over [`MAX_HEAD_BYTES`].
    Other,
    /// Nothing whole: the connection ended first.
    Ended,
}

/// Reads the request head.
fn read_head(reader: &mut BufReader<&Stream>) -> io::Result<Head> {
    let mut head = Vec::new();
    let mut limited = reader.by_ref().take(MAX_HEAD_BYTES);
    loop {
        let before = head.len();
        limited.read_until(b'\n', &mut head)?;
        let line = &head[before..];
        if line.is_empty() || !line.ends_with(b"\n") {
            return Ok(if limited.limit() == 0 {
                Head::Other
            } else {
                Head::Ended
            });
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let first = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let Ok(first) = std::str::from_utf8(first) else {
        return Ok(Head::Other);
    };
    let mut words = first.trim_end_matches(['\r', '\n']).split(' ');
    let (Some("CONNECT"), Some(authority), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Ok(Head::Other);
    };
    if !version.starts_with("HTTP/1.") {
        return Ok(Head::Other);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port.parse::<u16>().ok()),
        _ => (authority, None),
    };
    Ok(Head::Connect(Target {
        host: host.to_owned(),
        port: port.filter(|port| *port != 0),
    }))
}

/// Returns the addresses to try for a tunnel to `host` on `port`, none when
/// the name does not resolve; `None` when every address it resolves to is in
/// class `local`. Connects to nothing.
fn addresses(dial: Dial, host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    match dial {
        Dial::Fixed(address) => Some(vec![address]),
        Dial::System(resolve) => {
            let name = host.trim_start_matches('[').trim_end_matches(']');
            let resolved = resolve(name, port).unwrap_or_default();
            let public: Vec<SocketAddr> = resolved
                .iter()
                .copied()
                .filter(|address| !is_local_address(address.ip()))
                .collect();
            (resolved.is_empty() || !public.is_empty()).then_some(public)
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

/// Returns the 403 reply of a refusal, with the text `body`. Its header
/// carries the row `rule` and the host; the host is canonical or escaped, so
/// it holds no line break.
fn denial(rule: RuleId, host: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 403 Forbidden\r\nX-Eawf-Denial: {} host={host}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        rule.row().id,
        body.len()
    )
}

/// Copies bytes both ways until each side has closed its half. The bytes
/// are never parsed: TLS runs end to end between the Run and the host.
fn tunnel(mut from_client: BufReader<&Stream>, upstream: &TcpStream) -> io::Result<()> {
    let mut to_client = *from_client.get_ref();
    thread::scope(|scope| {
        thread::Builder::new()
            .name("eawf-egress-tunnel".to_owned())
            .spawn_scoped(scope, move || {
                let mut to_upstream = upstream;
                let _ = io::copy(&mut from_client, &mut to_upstream);
                let _ = upstream.shutdown(Shutdown::Write);
            })?;
        let mut from_upstream = upstream;
        let _ = io::copy(&mut from_upstream, &mut to_client);
        let _ = to_client.shutdown(Shutdown::Write);
        Ok(())
    })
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
    fn record(&self, _decision: EgressDecision) -> Result<(), NotRecorded> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use eawf_hook::rules::RuleId;
    use eawf_model::run::RunBinding;

    use super::{
        Connections, Cut, DecisionSink, Dial, EgressDecision, EgressRules, Host, HostReview,
        NoGrants, NotRecorded, Profile, Proxy, ProxyHandle, RunEgress, Stream, Verdict,
    };
    use crate::activity::Activity;
    use crate::policy::JailPolicy;
    use crate::provider::Provider;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// How long an end may take to close.
    const PROMPT: Duration = Duration::from_secs(1);

    /// How long any other step may take.
    const PATIENCE: Duration = Duration::from_secs(20);

    const REVIEWED: &str = "CONNECT index.crates.io:443 HTTP/1.1\r\n\r\n";

    /// Keeps every decision it receives.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<EgressDecision>>);

    impl DecisionSink for Recorder {
        fn record(&self, decision: EgressDecision) -> Result<(), NotRecorded> {
            self.0.lock().unwrap().push(decision);
            Ok(())
        }
    }

    /// A folder of its own for one test, removed with it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> std::io::Result<Self> {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "eawf-stop-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Serves a proxy of an implementing Run under `profile` in the folder
    /// `dir`.
    fn serve(
        dir: &Path,
        profile: Profile,
        dial: Dial,
        review: Option<Arc<dyn HostReview>>,
    ) -> std::io::Result<(ProxyHandle, Arc<Recorder>)> {
        let policy = JailPolicy::compile(profile, Activity::Implement, &RunBinding::Helper);
        let recorder = Arc::new(Recorder::default());
        let proxy = Proxy::bind(&dir.join("proxy.sock"))?.serve(RunEgress {
            rules: EgressRules::new(&policy, Provider::Claude, None),
            grants: Arc::new(NoGrants),
            quota: Arc::default(),
            sink: recorder.clone(),
            review,
            dial,
        })?;
        Ok((proxy, recorder))
    }

    /// Opens a connection to `proxy` that gives up a read after [`PROMPT`],
    /// and sends `request`.
    fn connect(proxy: &ProxyHandle, request: &str) -> std::io::Result<Stream> {
        let mut client = proxy.endpoint().connect()?;
        client.set_read_timeout(Some(PROMPT))?;
        client.write_all(request.as_bytes())?;
        Ok(client)
    }

    /// Allows the host it is asked for once told to, and says when asked.
    struct Held {
        asked: Mutex<Sender<()>>,
        answer: Mutex<Receiver<()>>,
    }

    impl Held {
        /// Returns it with what tells that it was asked, and what lets it
        /// answer.
        fn new() -> (Arc<Self>, Receiver<()>, Sender<()>) {
            let (asked, on_asked) = channel();
            let (answer, answered) = channel();
            let held = Self {
                asked: Mutex::new(asked),
                answer: Mutex::new(answered),
            };
            (Arc::new(held), on_asked, answer)
        }
    }

    impl HostReview for Held {
        fn review(&self, _host: &Host, decision: EgressDecision) -> EgressDecision {
            self.asked.lock().unwrap().send(()).unwrap();
            let _ = self.answer.lock().unwrap().recv_timeout(PATIENCE);
            EgressDecision {
                verdict: Verdict::Allow(RuleId::EgressReviewDomain),
                ..decision
            }
        }
    }

    /// Waits until no connection of the stopped proxy is at work any more.
    fn settled(recorder: &Arc<Recorder>) -> Vec<EgressDecision> {
        let deadline = Instant::now() + PATIENCE;
        while Arc::strong_count(recorder) > 1 {
            assert!(Instant::now() < deadline, "a connection is still at work");
            std::thread::sleep(Duration::from_millis(5));
        }
        recorder.0.lock().unwrap().clone()
    }

    #[test]
    fn proxy_stop_ends_an_open_tunnel_at_both_ends() -> TestResult {
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let dir = Scratch::new()?;
        let (proxy, recorder) = serve(
            &dir.0,
            Profile::Standard,
            Dial::Fixed(upstream.local_addr()?),
            None,
        )?;
        let request = "CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n";
        let mut client = connect(&proxy, request)?;
        let (mut far, _) = upstream.accept()?;
        far.write_all(b"x")?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\nx") {
            let mut byte = [0_u8; 1];
            client.read_exact(&mut byte)?;
            head.push(byte[0]);
        }
        far.set_read_timeout(Some(PROMPT))?;

        proxy.stop();

        assert_eq!(client.read(&mut [0_u8; 1])?, 0);
        assert_eq!(far.read(&mut [0_u8; 1])?, 0);
        assert_eq!(settled(&recorder).len(), 1);
        Ok(())
    }

    /// Writes to `stream` until its peer has taken nothing for a while.
    fn fill(mut stream: &TcpStream) -> std::io::Result<()> {
        stream.set_nonblocking(true)?;
        let deadline = Instant::now() + PATIENCE;
        let mut taken_at = Instant::now();
        while taken_at.elapsed() < Duration::from_millis(300) {
            assert!(Instant::now() < deadline, "the tunnel never fills up");
            match stream.write(&[0_u8; 64 * 1024]) {
                Ok(_) => taken_at = Instant::now(),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Neither end closes, and the client reads nothing.
    #[test]
    fn proxy_stop_ends_a_tunnel_whose_write_waits_on_a_full_buffer() -> TestResult {
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let dir = Scratch::new()?;
        let (proxy, recorder) = serve(
            &dir.0,
            Profile::Standard,
            Dial::Fixed(upstream.local_addr()?),
            None,
        )?;
        let request = "CONNECT api.anthropic.com:443 HTTP/1.1\r\n\r\n";
        let _client = connect(&proxy, request)?;
        let (far, _) = upstream.accept()?;
        fill(&far)?;

        let stopping = Instant::now();
        proxy.stop();

        assert!(stopping.elapsed() < PROMPT, "the stop waits for no write");
        assert_eq!(settled(&recorder).len(), 1);
        Ok(())
    }

    /// The dial comes after the stop, so the tunnel opens too late.
    #[test]
    fn proxy_stop_ends_a_connection_under_review_and_the_tunnel_it_opens_later() -> TestResult {
        let upstream = TcpListener::bind("127.0.0.1:0")?;
        let (review, on_asked, answer) = Held::new();
        let dir = Scratch::new()?;
        let (proxy, recorder) = serve(
            &dir.0,
            Profile::Strict,
            Dial::Fixed(upstream.local_addr()?),
            Some(review),
        )?;
        let mut client = connect(&proxy, REVIEWED)?;
        on_asked.recv_timeout(PATIENCE)?;

        let stopping = Instant::now();
        proxy.stop();

        assert!(stopping.elapsed() < PROMPT, "the stop waits for no review");
        assert_eq!(client.read(&mut [0_u8; 1])?, 0);
        answer.send(())?;
        let (mut far, _) = upstream.accept()?;
        far.set_read_timeout(Some(PROMPT))?;
        assert_eq!(far.read(&mut [0_u8; 1])?, 0);
        assert_eq!(settled(&recorder).len(), 1, "what was decided is kept");
        Ok(())
    }

    #[test]
    fn proxy_stop_keeps_the_refusal_of_a_connection_it_closed() -> TestResult {
        let (review, on_asked, answer) = Held::new();
        let resolve = |_: &str, port: u16| Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]);
        let dir = Scratch::new()?;
        let (proxy, recorder) =
            serve(&dir.0, Profile::Strict, Dial::System(resolve), Some(review))?;
        let _client = connect(&proxy, REVIEWED)?;
        on_asked.recv_timeout(PATIENCE)?;
        proxy.stop();
        answer.send(())?;

        let decisions = settled(&recorder);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert!(
            matches!(&decisions[0].verdict, Verdict::Deny(refusal)
                if refusal.rule_id == RuleId::EgressLocal),
            "{decisions:?}"
        );
        Ok(())
    }

    /// A connection can be accepted, or dialled, in the moment of the stop.
    #[test]
    fn proxy_stop_lets_no_connection_open_that_it_did_not_close() {
        struct Told(Sender<&'static str>, &'static str);
        impl Cut for Told {
            fn cut(&self) {
                self.0.send(self.1).unwrap();
            }
        }

        let connections = Arc::new(Connections::default());
        let (closed, on_closed) = channel();
        drop(connections.hold(Arc::new(Told(closed.clone(), "given up"))));
        let held = connections.hold(Arc::new(Told(closed.clone(), "open")));
        assert!(held.is_some());

        connections.stop();

        assert_eq!(on_closed.try_iter().collect::<Vec<_>>(), ["open"]);
        assert!(connections.hold(Arc::new(Told(closed, "late"))).is_none());
    }

    /// The client asked for nothing yet, so there is nothing to refuse.
    #[test]
    fn proxy_stop_ends_a_half_sent_request_and_records_no_refusal() -> TestResult {
        let dir = Scratch::new()?;
        let (proxy, recorder) = serve(
            &dir.0,
            Profile::Standard,
            Dial::Fixed(SocketAddr::from(([127, 0, 0, 1], 9))),
            None,
        )?;
        let mut client = connect(&proxy, "CONNECT api.anth")?;
        // Lets the proxy take the connection; one it did not is closed too.
        std::thread::sleep(Duration::from_millis(100));

        proxy.stop();

        assert_eq!(client.read(&mut [0_u8; 1])?, 0);
        assert_eq!(settled(&recorder), []);
        Ok(())
    }
}
