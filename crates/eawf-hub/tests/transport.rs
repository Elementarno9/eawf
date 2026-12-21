//! The hub transport. One conformance suite runs over the host's endpoint,
//! the Unix socket or the Windows named pipe, through the one listener
//! trait. The named pipe's own checks (bind and ping, a single instance,
//! the peer SID, a name another user took first) are Windows-only and run
//! on the gate's Windows leg.

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::server::{Hub, serve};
use eawf_hub::transport::{Listener, PeerIdentity};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::time::timeout;

type TestResult = Result<(), Box<dyn Error>>;

/// How long a client waits for an answer before failing.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The size of the large frame each direction carries.
const LARGE_FRAME: usize = 1024 * 1024;

/// A JSON-RPC client over any byte stream.
struct Client<S> {
    stream: BufReader<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    fn new(stream: S) -> Self {
        Self {
            stream: BufReader::new(stream),
        }
    }

    /// Sends one frame and its newline.
    async fn send(&mut self, frame: &str) -> io::Result<()> {
        let stream = self.stream.get_mut();
        stream.write_all(frame.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await
    }

    /// Reads one answer line; `None` at end of stream, `TimedOut` after
    /// [`ANSWER_WAIT`].
    async fn read(&mut self) -> io::Result<Option<Value>> {
        let mut line = String::new();
        let read = timeout(ANSWER_WAIT, self.stream.read_line(&mut line))
            .await
            .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))?;
        match read {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(serde_json::from_str(&line)?)),
            // A Windows pipe the server closed reads as broken, not empty.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Sends one frame and reads its answer.
    async fn call(&mut self, frame: &str) -> io::Result<Value> {
        self.send(frame).await?;
        self.read()
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "no answer"))
    }
}

/// A `daemon.ping` request with `id`.
fn ping(id: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "daemon.ping", "params": {}}).to_string()
}

/// The state of a hub run by `owner` that serves every operation.
fn hub(owner: PeerIdentity) -> Result<Arc<Hub>, Box<dyn Error>> {
    Ok(Arc::new(Hub {
        owner,
        dispatch: Dispatch::new(&TABLES),
        repos: eawf_hub::repo_state::Repos::new(eawf_hub::repo_state::Settings::new(
            eawf_store::record::WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: eawf_layout::Instance::parse("test")?,
            },
        )),
        started_at: std::time::SystemTime::now(),
        registry: eawf_hub::registry::RegistryTask::load(eawf_hub::registry::Identity::running(
            eawf_layout::Instance::parse("test")?,
            std::env::temp_dir().join("eawf-seam-no-registry"),
        )),
    }))
}

#[cfg(unix)]
mod host {
    use std::io;
    use std::path::PathBuf;

    use eawf_hub::transport::PeerIdentity;
    use eawf_hub::transport::unix::{self, SocketListener};
    use tempfile::TempDir;
    use tokio::net::UnixStream;

    /// A socket path in a folder of its own.
    pub struct Endpoint {
        _dir: TempDir,
        path: PathBuf,
    }

    impl Endpoint {
        pub fn new() -> io::Result<Self> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("hub.sock");
            Ok(Self { _dir: dir, path })
        }

        pub async fn bind(&self) -> io::Result<SocketListener> {
            unix::bind(&self.path)
        }

        pub async fn connect(&self) -> io::Result<UnixStream> {
            unix::connect(&self.path).await
        }
    }

    /// The user this test runs as.
    pub fn owner() -> io::Result<PeerIdentity> {
        Ok(PeerIdentity::Uid(eawf_platform::process::effective_uid()))
    }

    /// A user this test does not run as.
    pub fn stranger() -> io::Result<PeerIdentity> {
        Ok(PeerIdentity::Uid(
            eawf_platform::process::effective_uid().wrapping_add(1),
        ))
    }
}

#[cfg(windows)]
mod host {
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use eawf_hub::transport::PeerIdentity;
    use eawf_hub::transport::pipe::{self, PipeListener};
    use eawf_layout::{Endpoint as Roots, Env, Instance, System, User};
    use tokio::net::windows::named_pipe::NamedPipeClient;

    /// How long a client waits for a free pipe instance.
    const CONNECT_WAIT: Duration = Duration::from_secs(5);

    /// A user SID no test runs as.
    pub const STRANGER_SID: &str = "S-1-5-21-0-0-0-1001";

    /// A pipe of its own: the name of a fresh instance and the user's SID.
    pub struct Endpoint {
        pub name: String,
        pub sid: String,
    }

    impl Endpoint {
        /// Names the pipe of an instance no other test uses, through the
        /// layout's own pipe naming.
        pub fn new() -> io::Result<Self> {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let sid = eawf_platform::sid::current_user_sid()?;
            let unique = format!(
                "t{:08x}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let instance =
                Instance::parse(&unique).map_err(|error| io::Error::other(format!("{error}")))?;
            let user = User {
                system: System::Windows,
                env: Env::default(),
                home: std::env::temp_dir(),
            };
            match user.roots(&instance).endpoint {
                Roots::Pipe(endpoint) => Ok(Self {
                    name: endpoint.name(&sid),
                    sid,
                }),
                Roots::Socket(path) => Err(io::Error::other(format!(
                    "the Windows endpoint is a socket: {}",
                    path.display()
                ))),
            }
        }

        pub async fn bind(&self) -> io::Result<PipeListener> {
            pipe::bind(&self.name, &self.sid)
                .await
                .map_err(io::Error::other)
        }

        pub async fn connect(&self) -> io::Result<NamedPipeClient> {
            pipe::connect(&self.name, &self.sid, Instant::now() + CONNECT_WAIT)
                .await
                .map_err(io::Error::other)
        }
    }

    /// The user this test runs as.
    pub fn owner() -> io::Result<PeerIdentity> {
        Ok(PeerIdentity::Sid(eawf_platform::sid::current_user_sid()?))
    }

    /// A user this test does not run as.
    pub fn stranger() -> io::Result<PeerIdentity> {
        Ok(PeerIdentity::Sid(STRANGER_SID.to_owned()))
    }
}

#[tokio::test]
async fn transport_conformance_over_the_host_endpoint() -> TestResult {
    // Bind, and accept one client as the user the test runs as.
    let endpoint = host::Endpoint::new()?;
    let mut listener = endpoint.bind().await?;
    let (accepted, client) = tokio::join!(listener.accept(), endpoint.connect());
    let (_stream, peer) = accepted?;
    drop(client?);
    assert_eq!(peer, host::owner()?);

    // Ping.
    let served = tokio::spawn(serve(listener, hub(host::owner()?)?));
    let mut first = Client::new(endpoint.connect().await?);
    let answer = first.call(&ping(&json!(1))).await?;
    assert_eq!(answer["id"], 1);
    assert_eq!(answer["result"]["state"], "ready");

    // A 1 MiB frame each way: the id is echoed whole.
    let large = "x".repeat(LARGE_FRAME);
    let answer = first.call(&ping(&json!(large))).await?;
    assert_eq!(answer["id"].as_str().map(str::len), Some(LARGE_FRAME));
    assert_eq!(answer["result"]["state"], "ready");

    // Two clients at once, answered on their own connections.
    let mut second = Client::new(endpoint.connect().await?);
    second.send(&ping(&json!("second"))).await?;
    first.send(&ping(&json!("first"))).await?;
    assert_eq!(
        first.read().await?.ok_or("first: no answer")?["id"],
        "first"
    );
    assert_eq!(
        second.read().await?.ok_or("second: no answer")?["id"],
        "second"
    );
    served.abort();

    // A peer that is not the hub owner gets one -32000 answer, then the
    // connection closes.
    let other = host::Endpoint::new()?;
    let listener = other.bind().await?;
    let served = tokio::spawn(serve(listener, hub(host::stranger()?)?));
    let mut refused = Client::new(other.connect().await?);
    let refusal = refused.read().await?.ok_or("no refusal")?;
    assert_eq!(refusal["error"]["code"], -32000);
    assert_eq!(refusal["id"], Value::Null);
    assert!(
        refused.read().await?.is_none(),
        "the refused connection stays open"
    );
    served.abort();
    Ok(())
}

#[cfg(windows)]
mod windows_pipe {
    use std::os::windows::io::AsHandle as _;
    use std::time::{Duration, Instant};

    use eawf_hub::server::serve;
    use eawf_hub::transport::pipe::{self, BindError, ConnectError};
    use eawf_hub::transport::{Listener, PeerIdentity};
    use serde_json::json;
    use tokio::net::windows::named_pipe::ServerOptions;

    use super::{Client, TestResult, host, hub, ping};

    /// The longest the pipe may take from bind to answering ping ready in
    /// these tests; the spec's budget is 100 ms, the margin absorbs a
    /// loaded runner.
    const BIND_BUDGET: Duration = Duration::from_secs(2);

    /// The Administrators group, a valid owner for the elevated token of a
    /// hosted runner and not the user's SID, so a pipe it owns stands for
    /// one another user created first.
    const ADMINISTRATORS: &str = "S-1-5-32-544";

    #[tokio::test]
    async fn pipe_bind_and_ping() -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let started = Instant::now();
        let listener = endpoint.bind().await?;
        let served = tokio::spawn(serve(listener, hub(host::owner()?)?));
        let mut client = Client::new(endpoint.connect().await?);
        let answer = client.call(&ping(&json!(1))).await?;
        let elapsed = started.elapsed();
        served.abort();
        assert_eq!(answer["result"]["state"], "ready");
        assert!(
            elapsed < BIND_BUDGET,
            "ping answered {elapsed:?} after bind"
        );
        Ok(())
    }

    #[tokio::test]
    async fn pipe_single_instance() -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let first = endpoint.bind().await?;
        let second = pipe::bind(&endpoint.name, &endpoint.sid).await;
        assert!(
            matches!(second, Err(BindError::Running { .. })),
            "a second bind of the same user: {second:?}"
        );
        drop(first);
        let again = pipe::bind(&endpoint.name, &endpoint.sid).await;
        assert!(again.is_ok(), "the freed name binds again: {again:?}");
        Ok(())
    }

    #[tokio::test]
    async fn pipe_peer_sid() -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let mut listener = endpoint.bind().await?;
        let (accepted, client) = tokio::join!(listener.accept(), endpoint.connect());
        let (_stream, peer) = accepted?;
        drop(client?);
        assert_eq!(peer, PeerIdentity::Sid(endpoint.sid.clone()));

        let served = tokio::spawn(serve(listener, hub(host::stranger()?)?));
        let mut refused = Client::new(endpoint.connect().await?);
        let refusal = refused.read().await?.ok_or("no refusal")?;
        served.abort();
        assert_eq!(refusal["error"]["code"], -32000);
        let message = refusal["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&endpoint.sid), "{message}");
        assert!(message.contains(host::STRANGER_SID), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn pipe_squatted() -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let squatter = ServerOptions::new()
            .first_pipe_instance(true)
            .write_dac(true)
            .write_owner(true)
            .create(&endpoint.name)?;
        eawf_platform::pipe::protect(squatter.as_handle(), ADMINISTRATORS)?;
        // The hub's owner probe and the client each take one instance.
        let spares = [
            ServerOptions::new().create(&endpoint.name)?,
            ServerOptions::new().create(&endpoint.name)?,
        ];

        let bound = pipe::bind(&endpoint.name, &endpoint.sid).await;
        match bound {
            Err(BindError::Squatted { owner, .. }) => assert_eq!(owner, ADMINISTRATORS),
            other => return Err(format!("the hub bound a squatted name: {other:?}").into()),
        }

        let connected = pipe::connect(
            &endpoint.name,
            &endpoint.sid,
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        match connected {
            Err(ConnectError::ForeignOwner(foreign)) => {
                assert_eq!(foreign.owner, ADMINISTRATORS);
                assert!(
                    foreign.to_string().contains("is owned by another user"),
                    "{foreign}"
                );
            }
            other => return Err(format!("the client used a squatted pipe: {other:?}").into()),
        }
        drop((squatter, spares));
        Ok(())
    }
}
