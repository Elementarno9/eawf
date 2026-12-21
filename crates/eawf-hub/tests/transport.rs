//! The hub transport. One conformance suite runs over the host's endpoint,
//! the Unix socket or the Windows named pipe, through the one listener
//! trait. The named pipe's own checks (bind and ping, a single instance,
//! the peer SID, a name another user took first, the readiness wait, a
//! subscription that ends with its pipe) are Windows-only and run on the
//! gate's Windows leg. The Unix socket's own check, clients that hung up
//! before the hub accepted them, runs on the bound and the adopted socket.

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
    use std::path::{Path, PathBuf};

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

        pub fn path(&self) -> &Path {
            &self.path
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

#[cfg(unix)]
mod unix_socket {
    use std::os::unix::net::{UnixListener as StdListener, UnixStream as StdStream};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use eawf_hub::server::serve;
    use eawf_hub::transport::Listener;
    use eawf_hub::transport::activated::HubSocket;
    use serde_json::json;
    use tokio::net::{UnixListener, UnixStream};

    use super::{Client, TestResult, host, hub, ping};

    /// How many clients hang up before the hub accepts any. Paused for
    /// 50 ms each, as a failed accept is, they would hold the live client
    /// back for two seconds.
    const STALE_CLIENTS: usize = 40;

    /// How soon the live client queued behind them must be answered: well
    /// under the stall a pause per stale client makes, with margin for a
    /// loaded runner.
    const ANSWER_BUDGET: Duration = Duration::from_secs(1);

    /// Queues [`STALE_CLIENTS`] closed clients and then a live one that
    /// already sent ping on the socket at `path`, serves `listener`, and
    /// fails unless the live client is answered within [`ANSWER_BUDGET`].
    async fn answers_the_live_client_behind_stale_ones<L: Listener>(
        listener: L,
        path: &Path,
    ) -> TestResult {
        for _ in 0..STALE_CLIENTS {
            drop(StdStream::connect(path)?);
        }
        let mut live = Client::new(UnixStream::connect(path).await?);
        live.send(&ping(&json!("live"))).await?;

        let started = Instant::now();
        let served = tokio::spawn(serve(listener, hub(host::owner()?)?));
        let answer = live.read().await;
        let elapsed = started.elapsed();
        served.abort();
        let answer = answer?.ok_or("the live client: no answer")?;
        assert_eq!(answer["id"], "live");
        assert_eq!(answer["result"]["state"], "ready");
        assert!(
            elapsed < ANSWER_BUDGET,
            "the live client was answered {elapsed:?} after the hub started serving"
        );
        Ok(())
    }

    #[tokio::test]
    async fn transport_answers_a_live_client_queued_behind_hung_up_ones_on_the_bound_socket()
    -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let listener = endpoint.bind().await?;
        answers_the_live_client_behind_stale_ones(listener, endpoint.path()).await
    }

    #[tokio::test]
    async fn transport_answers_a_live_client_queued_behind_hung_up_ones_on_the_adopted_socket()
    -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let passed = StdListener::bind(endpoint.path())?;
        passed.set_nonblocking(true)?;
        let listener = HubSocket::Inherited(UnixListener::from_std(passed)?);
        answers_the_live_client_behind_stale_ones(listener, endpoint.path()).await
    }
}

#[cfg(windows)]
mod windows_pipe {
    use std::error::Error;
    use std::fs;
    use std::io;
    use std::os::windows::io::AsHandle as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use eawf_hub::ops::{Dispatch, TABLES};
    use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use eawf_hub::repo_state::{Repos, Settings};
    use eawf_hub::resolve::repo_for;
    use eawf_hub::server::{Hub, serve};
    use eawf_hub::transport::pipe::{self, BindError, ConnectError};
    use eawf_hub::transport::{Listener, PeerIdentity};
    use eawf_layout::{Class, Instance, Repo};
    use eawf_store::record::WriterInfo;
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use serde_json::json;
    use tokio::net::windows::named_pipe::ServerOptions;

    use super::{Client, TestResult, host, hub, ping};

    /// How long a closed connection may take to release its subscription.
    const RELEASE_WAIT: Duration = Duration::from_secs(20);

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

    #[tokio::test]
    async fn pipe_wait_reports_a_bound_pipe_ready_and_no_pipe_before_the_bind() -> TestResult {
        let endpoint = host::Endpoint::new()?;
        let before = eawf_platform::pipe::wait(&endpoint.name, Duration::from_millis(50));
        assert!(
            matches!(&before, Err(error) if error.kind() == io::ErrorKind::NotFound),
            "a name no hub bound: {before:?}"
        );

        let _listener = endpoint.bind().await?;
        let name = endpoint.name.clone();
        let started = Instant::now();
        let waited =
            tokio::task::spawn_blocking(move || eawf_platform::pipe::wait(&name, BIND_BUDGET))
                .await?;
        assert!(waited.is_ok(), "a bound, healthy pipe: {waited:?}");
        assert!(
            started.elapsed() < BIND_BUDGET,
            "ready only after {:?}",
            started.elapsed()
        );
        Ok(())
    }

    /// A managed tree of project `ABC` outside git under `home`, and the
    /// registry there that holds it.
    fn registered(home: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let dir = home.join("main");
        fs::create_dir_all(&dir)?;
        let dir = fs::canonicalize(dir)?;
        let repo = Repo {
            main_root: dir.clone(),
            class: Class::Managed,
        };
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&dir)?,
            main_root: dir.clone(),
            common_dir: None,
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [("ABC".to_owned(), entry)].into(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        Ok(dir)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pipe_subscription_ends_its_bus_feed_when_the_pipe_closes() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = fs::canonicalize(dir.path())?;
        let cwd = registered(&home)?;
        let instance = Instance::parse("test")?;
        let hub = Arc::new(Hub {
            owner: host::owner()?,
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(Settings::new(WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: instance.clone(),
            })),
            registry: RegistryTask::load(Identity::running(instance, home)),
            started_at: std::time::SystemTime::now(),
        });
        let endpoint = host::Endpoint::new()?;
        let listener = endpoint.bind().await?;
        let served = tokio::spawn(serve(listener, Arc::clone(&hub)));

        let mut client = Client::new(endpoint.connect().await?);
        let subscribe = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "projection.subscribe",
            "params": {"cwd": cwd, "kinds": ["task.status"]},
        });
        let ack = client.call(&subscribe.to_string()).await?;
        assert_eq!(
            ack["result"],
            json!({"ok": true, "backlog_count": 0}),
            "{ack}"
        );
        let state = repo_for(&hub, &cwd)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        // Each live subscription holds the one weak handle on the bus.
        assert_eq!(Arc::weak_count(state.bus()), 1);

        drop(client);
        let deadline = Instant::now() + RELEASE_WAIT;
        while Arc::weak_count(state.bus()) != 0 {
            assert!(
                Instant::now() < deadline,
                "the closed pipe still holds its subscription"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        served.abort();
        Ok(())
    }
}
