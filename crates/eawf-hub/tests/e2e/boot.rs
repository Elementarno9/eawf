//! The hub's boot path: ping and the JSON-RPC error codes, the single
//! instance, the runtime knobs and diagnostics files, and a boot that
//! needs no repository. Process tests run a real `eawfd` in a temporary
//! home through the test kit; seam tests drive the server in process.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::future::pending;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use eawf_hub::diagnostics::{HubLog, LOG_ROTATE_BYTES};
use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, RegistryTask};
use eawf_hub::server::{Hub as ServerHub, HubParts, MAX_FRAME_BYTES, serve, serve_until_idle};
use eawf_hub::transport::{Listener, PeerIdentity};
use eawf_layout::Instance;
use eawf_testkit::{Hub, TestHome};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

type TestResult = Result<(), Box<dyn Error>>;

/// The longest a hub may take from exec to answering ping ready in these
/// tests; the spec's bind budget is 100 ms, the margin absorbs a loaded
/// machine.
const BOOT_BUDGET: Duration = Duration::from_secs(2);

/// How long an in-process client waits for an answer before failing.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------- seams

/// A listener that hands out one prepared connection, then waits forever.
struct OneConnection(Option<(UnixStream, PeerIdentity)>);

impl Listener for OneConnection {
    type Stream = UnixStream;

    async fn accept(&mut self) -> io::Result<(UnixStream, PeerIdentity)> {
        match self.0.take() {
            Some(connection) => Ok(connection),
            None => pending().await,
        }
    }
}

const OWNER: u32 = 4242;

/// Builds a hub owned by [`OWNER`] serving `dispatch`, with no repository
/// and no registry.
fn seam_hub(dispatch: Dispatch) -> io::Result<Arc<ServerHub>> {
    Ok(Arc::new(ServerHub::new(HubParts {
        dispatch,
        ..HubParts::new(
            PeerIdentity::Uid(OWNER),
            eawf_hub::repo_state::Repos::new(eawf_hub::repo_state::Settings::new(
                eawf_store::record::WriterInfo {
                    version: env!("CARGO_PKG_VERSION")
                        .parse()
                        .map_err(io::Error::other)?,
                    instance: eawf_layout::Instance::parse("test").map_err(io::Error::other)?,
                },
            )),
            RegistryTask::load(Identity::running(
                Instance::parse("test").map_err(io::Error::other)?,
                std::env::temp_dir().join("eawf-seam-no-registry"),
            )),
        )
    })))
}

/// Serves `dispatch` to one connection whose peer is `peer`, with the hub
/// owned by [`OWNER`], and returns the client end.
fn serve_one(dispatch: Dispatch, peer: u32) -> io::Result<BufReader<UnixStream>> {
    let (server, client) = UnixStream::pair()?;
    let hub = seam_hub(dispatch)?;
    tokio::spawn(serve(
        OneConnection(Some((server, PeerIdentity::Uid(peer)))),
        hub,
    ));
    Ok(BufReader::new(client))
}

/// Sends one frame on `client` and reads one answer line; `None` at end of
/// stream.
async fn exchange(client: &mut BufReader<UnixStream>, frame: &str) -> io::Result<Option<Value>> {
    client.get_mut().write_all(frame.as_bytes()).await?;
    client.get_mut().write_all(b"\n").await?;
    read_answer(client).await
}

/// Reads one answer line; `None` at end of stream, `TimedOut` after
/// [`ANSWER_WAIT`], so a hub that never answers fails the test.
async fn read_answer(client: &mut BufReader<UnixStream>) -> io::Result<Option<Value>> {
    let mut line = String::new();
    let read = timeout(ANSWER_WAIT, client.read_line(&mut line))
        .await
        .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))??;
    if read == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&line)?))
}

#[tokio::test]
async fn jsonrpc_error_codes_frame_at_the_cap_ending_in_crlf_is_read() -> TestResult {
    let mut client = serve_one(Dispatch::new(&TABLES), OWNER)?;
    let head = r#"{"jsonrpc":"2.0","id":1,"method":"daemon.ping","params":{"pad":""#;
    let tail = r#""}}"#;
    let pad = MAX_FRAME_BYTES - head.len() - tail.len();
    let at_cap = format!("{head}{}{tail}\r", "x".repeat(pad));
    let answer = exchange(&mut client, &at_cap).await?.ok_or("no answer")?;
    assert_eq!(
        answer["error"]["code"], -32602,
        "a frame at the cap with CRLF is read"
    );

    // A carriage return the cap's allowance admits, followed by a byte
    // that is not the line feed, makes the frame one byte over.
    let over = format!("{head}{}{tail}\rx", "x".repeat(pad));
    client.get_mut().write_all(over.as_bytes()).await?;
    let refusal = read_answer(&mut client).await?.ok_or("no refusal")?;
    assert_eq!(refusal["error"]["code"], -32600);
    assert!(
        read_answer(&mut client).await?.is_none(),
        "connection stays open"
    );
    Ok(())
}

#[tokio::test]
async fn jsonrpc_error_codes_frame_over_16_mib_answers_32600_and_closes() -> TestResult {
    let mut client = serve_one(Dispatch::new(&TABLES), OWNER)?;
    let head = r#"{"jsonrpc":"2.0","id":1,"method":"daemon.ping","params":{"pad":""#;
    let tail = r#""}}"#;
    let pad = MAX_FRAME_BYTES - head.len() - tail.len();
    let at_cap = format!("{head}{}{tail}", "x".repeat(pad));
    assert_eq!(at_cap.len(), MAX_FRAME_BYTES);
    let answer = exchange(&mut client, &at_cap).await?.ok_or("no answer")?;
    assert_eq!(
        answer["error"]["code"], -32602,
        "a frame at the cap is read"
    );

    // One byte over the cap, sent without its line end: the hub must not
    // wait for one to refuse it.
    let over = format!("{head}{}{tail}", "x".repeat(pad + 1));
    client.get_mut().write_all(over.as_bytes()).await?;
    let refusal = read_answer(&mut client).await?.ok_or("no refusal")?;
    assert_eq!(refusal["error"]["code"], -32600);
    assert_eq!(refusal["id"], Value::Null);
    assert!(
        read_answer(&mut client).await?.is_none(),
        "connection stays open"
    );
    Ok(())
}

#[tokio::test]
async fn boot_runtime_idle_exit_waits_for_the_last_connection_then_drains() -> TestResult {
    let window = Duration::from_millis(200);
    let hub = seam_hub(Dispatch::new(&TABLES))?;
    let (server, client) = UnixStream::pair()?;
    let served = tokio::spawn(serve_until_idle(
        OneConnection(Some((server, PeerIdentity::Uid(OWNER)))),
        Arc::clone(&hub),
        window,
    ));
    let mut client = BufReader::new(client);
    tokio::time::sleep(window * 3).await;
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"daemon.ping"}"#;
    let answer = exchange(&mut client, ping).await?.ok_or("no answer")?;
    assert_eq!(answer["result"]["state"], "ready");
    tokio::time::sleep(window * 3).await;
    assert!(
        !served.is_finished(),
        "the hub exited with a connection open"
    );

    let closed = Instant::now();
    drop(client);
    timeout(window * 10, served).await??;
    assert!(
        closed.elapsed() >= window,
        "the hub exited before the window passed"
    );
    timeout(ANSWER_WAIT, hub.repos.drained()).await?;
    Ok(())
}

#[tokio::test]
async fn boot_runtime_refuses_a_peer_of_another_uid_with_32000() -> TestResult {
    let mut stranger = serve_one(Dispatch::new(&TABLES), OWNER + 1)?;
    let refusal = read_answer(&mut stranger).await?.ok_or("no refusal")?;
    assert_eq!(refusal["error"]["code"], -32000);
    assert_eq!(refusal["id"], Value::Null);
    assert!(
        read_answer(&mut stranger).await?.is_none(),
        "connection stays open"
    );

    let mut owner = serve_one(Dispatch::new(&TABLES), OWNER)?;
    let answer = exchange(
        &mut owner,
        r#"{"jsonrpc":"2.0","id":1,"method":"daemon.ping"}"#,
    )
    .await?
    .ok_or("no answer")?;
    assert_eq!(answer["result"]["state"], "ready");
    Ok(())
}

#[tokio::test]
async fn jsonrpc_error_codes_notification_gets_no_answer() -> TestResult {
    let mut client = serve_one(Dispatch::new(&TABLES), OWNER)?;
    let answer = exchange(
        &mut client,
        "{\"jsonrpc\":\"2.0\",\"method\":\"daemon.ping\"}\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"daemon.ping\"}",
    )
    .await?
    .ok_or("no answer")?;
    assert_eq!(answer["id"], 7, "the notification was answered");
    Ok(())
}

#[test]
fn boot_runtime_has_two_workers_and_sixteen_blocking_threads() -> TestResult {
    let runtime = eawf_hub::runtime::build()?;
    assert_eq!(runtime.metrics().num_workers(), 2);
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    runtime.block_on(async {
        let tasks: Vec<_> = (0..40)
            .map(|_| {
                let (active, peak) = (Arc::clone(&active), Arc::clone(&peak));
                tokio::task::spawn_blocking(move || {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                    active.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for task in tasks {
            task.await?;
        }
        Ok::<_, tokio::task::JoinError>(())
    })?;
    assert_eq!(peak.load(Ordering::SeqCst), 16);
    Ok(())
}

#[test]
fn boot_runtime_rotates_hub_log_at_10_mib_keeping_3_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("log").join("hub.log");
    let log = HubLog::open(&path)?;
    let line = format!("{}\n", "x".repeat(1023));
    let lines = usize::try_from(LOG_ROTATE_BYTES * 7 / 2)? / line.len();
    for _ in 0..lines {
        (&log).write_all(line.as_bytes())?;
    }
    let mut names: Vec<String> = fs::read_dir(dir.path().join("log"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    names.sort();
    assert_eq!(names, ["hub.log", "hub.log.1", "hub.log.2"]);
    for name in &names {
        let len = fs::metadata(dir.path().join("log").join(name))?.len();
        assert!(len <= LOG_ROTATE_BYTES, "{name} holds {len} bytes");
        assert_eq!(len % 1024, 0, "{name} split a line");
    }
    assert_eq!(
        fs::metadata(dir.path().join("log").join("hub.log.1"))?.len(),
        LOG_ROTATE_BYTES
    );
    Ok(())
}

// ------------------------------------------------------------ processes

/// Starts a hub in `home` and returns it with the time from exec to the
/// first ready ping.
fn timed_spawn(home: TestHome) -> io::Result<(Hub, Duration)> {
    let started = Instant::now();
    let hub = home.spawn()?;
    Ok((hub, started.elapsed()))
}

/// The `fields` of every JSON line of the hub's log.
fn log_fields(home: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let text = fs::read_to_string(home.join("log").join("hub.log"))?;
    text.lines()
        .map(|line| Ok(serde_json::from_str::<Value>(line)?["fields"].clone()))
        .collect()
}

#[test]
fn jsonrpc_error_codes_over_the_socket() -> TestResult {
    let hub = Hub::spawn()?;
    let mut client = hub.client()?;

    let ping = client.call("daemon.ping", &json!({}))?;
    // The booted hub names the executable it started from, for the
    // client's stale-build check.
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_eawfd"))?;
    let len = fs::metadata(&exe)?.len();
    assert_eq!(ping["result"]["protocol"], "1.0");
    assert_eq!(ping["result"]["state"], "ready");
    assert_eq!(ping["result"]["executable"]["path"], json!(exe), "{ping}");
    assert_eq!(ping["result"]["executable"]["len"], len, "{ping}");
    let bare = client.send(br#"{"jsonrpc":"2.0","id":2,"method":"daemon.ping"}"#)?;
    assert_eq!(bare["result"]["protocol"], "1.0");

    let parse = client.send(b"daemon.ping please")?;
    assert_eq!(
        (parse["error"]["code"].clone(), parse["id"].clone()),
        (json!(-32700), Value::Null)
    );
    let invalid = client.send(br#"{"jsonrpc":"1.0","id":3,"method":"daemon.ping"}"#)?;
    assert_eq!(
        (invalid["error"]["code"].clone(), invalid["id"].clone()),
        (json!(-32600), json!(3))
    );
    let unknown = client.call("daemon.reboot", &json!({}))?;
    assert_eq!(unknown["error"]["code"], -32601);
    let params = client.call("daemon.ping", &json!({ "verbose": true }))?;
    assert_eq!(params["error"]["code"], -32602);

    let after = client.call("daemon.ping", &json!({}))?;
    assert_eq!(
        after["result"]["state"], "ready",
        "an error closed the connection"
    );
    Ok(())
}

#[test]
fn second_start_prints_the_running_pid_exits_0_and_leaves_the_first_serving() -> TestResult {
    let hub = Hub::spawn()?;
    let second = hub.home().eawfd().stdout(Stdio::piped()).output()?;
    assert_eq!(second.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(second.stdout)?,
        format!("hub already running (pid {})\n", hub.pid())
    );
    let ping = hub.client()?.call("daemon.ping", &json!({}))?;
    assert_eq!(ping["result"]["state"], "ready");
    Ok(())
}

#[test]
fn boot_runtime_writes_hub_json_and_logs_json_lines() -> TestResult {
    let hub = Hub::spawn()?;
    let hub_json: Value = serde_json::from_slice(&fs::read(&hub.home().roots().hub_json)?)?;
    let keys: Vec<&String> = hub_json
        .as_object()
        .ok_or("not an object")?
        .keys()
        .collect();
    assert_eq!(keys, ["pid", "started_at", "version"]);
    assert_eq!(hub_json["pid"], hub.pid());
    assert_eq!(hub_json["version"], env!("CARGO_PKG_VERSION"));
    let started_at = hub_json["started_at"].as_str().ok_or("no start time")?;
    assert!(
        started_at.len() >= 20 && started_at.ends_with('Z'),
        "{started_at}"
    );
    assert_eq!(started_at.as_bytes()[10], b'T', "{started_at}");

    let fields = log_fields(hub.home().path())?;
    assert!(
        fields.iter().any(|f| f["message"] == "hub bound"),
        "{fields:?}"
    );

    let run = hub.home().path().join("run");
    let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&run)?.permissions());
    assert_eq!(mode & 0o777, 0o700);
    Ok(())
}

/// Kills and reaps a hub started outside the test kit.
#[cfg(target_os = "linux")]
struct KillOnDrop(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn boot_runtime_raises_the_open_files_soft_limit_to_8192_capped_by_hard() -> TestResult {
    /// The soft and hard `Max open files` of `/proc/<pid>/limits`.
    fn open_files(pid: u32) -> Result<(u64, u64), Box<dyn Error>> {
        let limits = fs::read_to_string(format!("/proc/{pid}/limits"))?;
        let line = limits
            .lines()
            .find(|line| line.starts_with("Max open files"))
            .ok_or("no open files line")?;
        let mut values = line["Max open files".len()..]
            .split_whitespace()
            .map(|value| {
                if value == "unlimited" {
                    Ok(u64::MAX)
                } else {
                    value.parse()
                }
            });
        Ok((
            values.next().ok_or("no soft")??,
            values.next().ok_or("no hard")??,
        ))
    }
    // The hub starts under a soft limit of 1024, so the raise is visible
    // whatever limit the test runner itself has.
    let home = TestHome::new()?;
    let eawfd = home.eawfd();
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "ulimit -Sn 1024 && exec \"$0\" hub run --foreground"])
        .arg(eawfd.get_program())
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    for (key, value) in eawfd.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let hub = KillOnDrop(command.spawn()?);
    let eawf_layout::Endpoint::Socket(socket) = &home.roots().endpoint else {
        return Err("a test home has a socket".into());
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while eawf_testkit::Client::connect(socket).is_err() {
        assert!(Instant::now() < deadline, "the hub did not bind");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (soft, hard) = open_files(hub.0.id())?;
    assert_eq!(soft, hard.clamp(1024, 8192));
    Ok(())
}

#[test]
fn boot_without_repository_anchor_answers_ready_with_no_registry() -> TestResult {
    let home = TestHome::new()?;
    let registry = home.path().join("registry.json");
    let (hub, elapsed) = timed_spawn(home)?;
    assert!(elapsed < BOOT_BUDGET, "ready after {elapsed:?}");
    assert!(!registry.exists(), "boot wrote a registry");
    let fields = log_fields(hub.home().path())?;
    assert!(
        fields
            .iter()
            .any(|f| f["message"] == "registry read" && f["repos"] == 0),
        "{fields:?}"
    );
    Ok(())
}

#[test]
fn boot_without_repository_anchor_answers_ready_with_a_missing_repository() -> TestResult {
    let home = TestHome::new()?;
    let gone = home.path().join("gone").join("abc");
    let registry = json!({
        "format": 2,
        "repos": {
            "ABC": {
                "code": "ABC",
                "repo_id": "0123456789abcdef",
                "main_root": gone,
                "common_dir": gone.join(".git"),
                "workspace": null,
                "registered_at": "2026-12-20T00:00:00Z",
            }
        },
        "workspaces": {},
    });
    fs::write(home.path().join("registry.json"), registry.to_string())?;
    let (hub, elapsed) = timed_spawn(home)?;
    assert!(elapsed < BOOT_BUDGET, "ready after {elapsed:?}");
    let ping = hub.client()?.call("daemon.ping", &json!({}))?;
    assert_eq!(ping["result"]["state"], "ready");
    assert!(!gone.exists(), "boot touched the repository path");
    let fields = log_fields(hub.home().path())?;
    assert!(
        fields
            .iter()
            .any(|f| f["message"] == "registry read" && f["repos"] == 1),
        "{fields:?}"
    );
    Ok(())
}

/// A test home whose `run/hub.sock` is past every platform's `sun_path`,
/// the short-root socket a client resolves for it, and the `eawfd` run
/// there, killed on drop with the short-root folder removed.
struct DeepHome {
    _parent: tempfile::TempDir,
    home: std::path::PathBuf,
    eawfd: std::path::PathBuf,
    socket: std::path::PathBuf,
    hub_json: std::path::PathBuf,
    child: Option<std::process::Child>,
}

impl DeepHome {
    fn new() -> Result<Self, Box<dyn Error>> {
        use eawf_layout::{Endpoint, System, User};
        use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};

        let parent = tempfile::Builder::new()
            .prefix("eawf-deep-")
            .tempdir_in("/tmp")?;
        // Past the 108 bytes of Linux `sun_path` with `run/hub.sock` added.
        let home = parent.path().join("d".repeat(100));
        fs::create_dir(&home)?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        let record = json!({
            "instance": "test-0000beef",
            "version": env!("CARGO_PKG_VERSION"),
            "bin_dir": eawfd.parent(),
            "store_format": { "read_min": FORMAT_READ_MIN, "write": FORMAT_WRITE },
            "protocol": 1,
            "installed_at": "2026-01-01T00:00:00Z",
        });
        fs::write(home.join("instance.json"), record.to_string())?;
        assert!(home.join("run").join("hub.sock").as_os_str().len() > 108);
        let roots = User {
            system: System::host(),
            env: [("EAWF_HOME", &home)].into_iter().collect(),
            home: parent.path().to_path_buf(),
        }
        .roots(&Instance::parse("test-0000beef")?);
        let Endpoint::Socket(socket) = roots.endpoint else {
            return Err("a Unix test home has no socket endpoint".into());
        };
        Ok(Self {
            _parent: parent,
            home,
            eawfd,
            socket,
            hub_json: roots.hub_json,
            child: None,
        })
    }

    fn run(&self) -> &Path {
        self.socket.parent().unwrap_or(&self.socket)
    }

    /// Starts `eawfd hub run --foreground` in the home, its stderr piped.
    fn start(&mut self) -> io::Result<&mut std::process::Child> {
        let mut eawfd = eawf_layout::process::command(&self.eawfd);
        let child = eawf_testkit::without_logins(&mut eawfd, &self.home.join("operator"))
            .args(["hub", "run", "--foreground"])
            .current_dir(&self.home)
            .env("EAWF_HOME", &self.home)
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(self.child.insert(child))
    }
}

impl Drop for DeepHome {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(self.run());
    }
}

#[test]
fn boot_in_a_home_too_deep_for_its_socket_serves_from_the_short_root() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let mut deep = DeepHome::new()?;
    assert!(deep.socket.starts_with("/tmp"), "{:?}", deep.socket);
    assert!(deep.socket.as_os_str().len() < 104, "{:?}", deep.socket);
    let socket = deep.socket.clone();
    let child = deep.start()?;
    let deadline = Instant::now() + BOOT_BUDGET;
    let ping = loop {
        if let Some(status) = child.try_wait()? {
            return Err(format!("eawfd exited with {status}").into());
        }
        if let Ok(mut client) = eawf_testkit::Client::connect(&socket)
            && let Ok(answer) = client.call("daemon.ping", &json!({}))
        {
            break answer;
        }
        if Instant::now() > deadline {
            return Err("eawfd did not answer within the boot budget".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(ping["result"]["state"], "ready");
    assert!(deep.hub_json.is_file(), "no hub.json beside the socket");
    let mode = fs::metadata(deep.run())?.permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    Ok(())
}

#[test]
fn boot_refuses_a_short_root_socket_folder_open_to_other_users() -> TestResult {
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt as _;

    let mut deep = DeepHome::new()?;
    let run = deep.run().to_path_buf();
    fs::create_dir(&run)?;
    fs::set_permissions(&run, fs::Permissions::from_mode(0o777))?;
    let child = deep.start()?;
    let deadline = Instant::now() + BOOT_BUDGET;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            return Err("eawfd served from a folder open to others".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr)?;
    }
    assert_eq!(status.code(), Some(5), "{stderr}");
    assert!(
        stderr.contains(&format!("socket folder {} has mode 777", run.display())),
        "{stderr}"
    );
    assert!(!deep.socket.exists(), "a socket was bound");
    assert_eq!(fs::metadata(&run)?.permissions().mode() & 0o777, 0o777);
    Ok(())
}
