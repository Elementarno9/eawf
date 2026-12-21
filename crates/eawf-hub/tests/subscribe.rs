//! `projection.subscribe` over an in-process hub: the answer and then the
//! frames of each committed record, a resume from a mid-stream cursor, the
//! refusal of a cursor past the bus limit, a slow subscriber that never
//! holds up the writer, route and key selection, and a subscription that
//! ends with its connection.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eawf_hub::bus::{BUS_LIMIT, SUBSCRIBER_QUEUE};
use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, answer, serve};
use eawf_hub::transport::{Listener, PeerIdentity};
use eawf_layout::{Class, Instance, Repo};
use eawf_model::error::ErrorCode;
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, RunStatusSet, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

type TestResult = Result<(), Box<dyn Error>>;

/// The longest a test waits for a frame or a step the hub takes on its own.
const PATIENCE: Duration = Duration::from_secs(20);

/// How long a test watches for a frame that must not come.
const QUIET: Duration = Duration::from_millis(300);

/// The project code of the fixture repository.
const PROJECT: &str = "ABC";

/// The bytes one in-memory connection buffers in each direction.
const PIPE_BYTES: usize = 64 * 1024;

/// Hands the hub the server ends of in-memory connections, each from the
/// hub owner.
struct Pipes(mpsc::UnboundedReceiver<DuplexStream>);

impl Listener for Pipes {
    type Stream = DuplexStream;

    async fn accept(&mut self) -> io::Result<(DuplexStream, PeerIdentity)> {
        let stream = self
            .0
            .recv()
            .await
            .ok_or_else(|| io::Error::other("no more connections"))?;
        Ok((stream, PeerIdentity::Uid(0)))
    }
}

/// One client connection that reads frames line by line.
struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Client {
    /// Sends `method` with `params` and returns the answer, the first
    /// frame that follows.
    async fn call(&mut self, method: &str, params: &Value) -> Result<Value, Box<dyn Error>> {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        self.frame().await
    }

    /// Reads the next frame.
    async fn frame(&mut self) -> Result<Value, Box<dyn Error>> {
        let mut line = String::new();
        let read = tokio::time::timeout(PATIENCE, self.reader.read_line(&mut line)).await??;
        if read == 0 {
            return Err("the hub closed the connection".into());
        }
        Ok(serde_json::from_str(&line)?)
    }

    /// Returns whether a frame arrives within [`QUIET`].
    async fn quiet(&mut self) -> bool {
        let mut line = String::new();
        tokio::time::timeout(QUIET, self.reader.read_line(&mut line))
            .await
            .is_err()
    }
}

/// An in-process hub serving in-memory connections, with one registered
/// repository outside git.
struct Harness {
    _root: TempDir,
    cwd: PathBuf,
    hub: Arc<Hub>,
    connect: mpsc::UnboundedSender<DuplexStream>,
    serving: JoinHandle<()>,
}

impl Harness {
    fn new(settings: Settings) -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let home = fs::canonicalize(root.path())?;
        let main = managed(&home.join("main"))?;
        Registry {
            repos: [(PROJECT.to_owned(), entry(&main)?)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let hub = Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(settings),
            registry: RegistryTask::load(Identity::running(Instance::parse("test")?, home)),
            started_at: std::time::SystemTime::now(),
        });
        let (connect, accepted) = mpsc::unbounded_channel();
        let serving = tokio::spawn(serve(Pipes(accepted), Arc::clone(&hub)));
        Ok(Self {
            _root: root,
            cwd: main.join("sub"),
            hub,
            connect,
            serving,
        })
    }

    fn client(&self) -> Result<Client, Box<dyn Error>> {
        let (client, server) = tokio::io::duplex(PIPE_BYTES);
        self.connect.send(server)?;
        let (read, writer) = tokio::io::split(client);
        Ok(Client {
            reader: BufReader::new(read),
            writer,
            next_id: 0,
        })
    }

    /// Returns the repository as a request from the fixture's `cwd` opens it.
    async fn state(&self) -> Result<Arc<RepoState>, Box<dyn Error>> {
        repo_for(&self.hub, &self.cwd)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    /// The parameters of a subscription from the fixture's `cwd` with the
    /// fields of `extra`.
    fn params(&self, extra: &Value) -> Value {
        let mut params = json!({"cwd": self.cwd});
        if let (Some(params), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            params.extend(extra.clone());
        }
        params
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test")?,
    })
}

/// Makes `dir` a managed tree of [`PROJECT`] outside git.
fn managed(dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(dir.join("sub"))?;
    let repo = Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    };
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{PROJECT}\"\n"),
    )?;
    Ok(fs::canonicalize(dir)?)
}

fn entry(dir: &Path) -> Result<RepoEntry, Box<dyn Error>> {
    Ok(RepoEntry {
        code: PROJECT.parse()?,
        repo_id: repo_id(dir)?,
        main_root: dir.to_path_buf(),
        common_dir: None,
        workspace: None,
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    })
}

/// A `task.status` record moving Task `number` to the status at `step`.
fn task(number: u32, step: usize) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("{PROJECT}-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::ALL[step % TaskStatus::ALL.len()],
            request: None,
        }),
    })
}

fn run(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet {
            run: format!("RUN-{number:08}").parse::<RunKey>()?,
            status: RunStatus::ALL[0],
            request: None,
        }),
    })
}

/// Queues every record of `records` and waits until each is committed.
async fn commit(state: &RepoState, records: Vec<NewRecord>) -> TestResult {
    let mut answers = Vec::with_capacity(records.len());
    for record in records {
        answers.push(state.submit(record)?);
    }
    for answer in answers {
        answer.await?;
    }
    Ok(())
}

/// The status wire name of the status at `step`.
fn status(step: usize) -> &'static str {
    TaskStatus::ALL[step % TaskStatus::ALL.len()].as_str()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_resume_from_a_mid_stream_patch_receives_the_backlog_then_live_frames()
-> TestResult {
    let harness = Harness::new(Settings::new(writer_info()?))?;
    let mut first = harness.client()?;
    let ack = first
        .call(
            "projection.subscribe",
            &harness.params(&json!({"route": "task.detail"})),
        )
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 0}));

    let state = harness.state().await?;
    commit(&state, vec![task(1, 0)?, task(2, 0)?, task(3, 0)?]).await?;
    let mut ids = Vec::new();
    for number in 1..=3 {
        let frame = first.frame().await?;
        assert_eq!(frame["method"], "projection.patch");
        assert_eq!(frame["params"]["patch"]["route"], "task.detail");
        assert_eq!(
            frame["params"]["patch"]["key"],
            format!("{PROJECT}-{number:04}")
        );
        ids.push(frame["params"]["event_id"].clone());
    }

    let mut resumed = harness.client()?;
    let ack = resumed
        .call(
            "projection.subscribe",
            &harness.params(&json!({"route": "task.detail", "since_event_id": ids[1]})),
        )
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 1}));
    commit(&state, vec![task(4, 1)?]).await?;

    let backlog = resumed.frame().await?;
    assert_eq!(backlog["params"]["event_id"], ids[2]);
    assert_eq!(backlog["params"]["patch"]["key"], format!("{PROJECT}-0003"));
    let live = resumed.frame().await?;
    assert_eq!(live["method"], "projection.patch");
    assert_eq!(live["params"]["patch"]["key"], format!("{PROJECT}-0004"));
    assert_eq!(live["params"]["patch"]["data"]["status"], status(1));
    let same = first.frame().await?;
    assert_eq!(same["params"]["event_id"], live["params"]["event_id"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_resume_past_the_bus_limit_is_refused_and_a_slow_subscriber_never_holds_the_writer()
-> TestResult {
    let harness = Harness::new(Settings::new(writer_info()?))?;
    let mut slow = harness.client()?;
    let ack = slow
        .call("projection.subscribe", &harness.params(&json!({})))
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 0}));
    let state = harness.state().await?;
    commit(&state, vec![task(1, 0)?]).await?;
    let pushed = slow.frame().await?;
    assert_eq!(pushed["method"], "event.push");
    assert_eq!(pushed["params"]["event"]["record"]["kind"], "task.status");
    let oldest = pushed["params"]["event"]["event_id"].clone();

    // `slow` reads nothing more: its connection buffer, its push queue and
    // its subscription queue fill, and the bus drops it, while every
    // record still commits.
    let flood = u32::try_from(BUS_LIMIT + SUBSCRIBER_QUEUE)? + 100;
    let mut records = Vec::new();
    for number in 0..flood {
        records.push(task(2 + number % 9000, usize::try_from(number)?)?);
    }
    tokio::time::timeout(PATIENCE, commit(&state, records)).await??;
    let mut delivered = 0;
    while !slow.quiet().await {
        delivered += 1;
    }
    assert!(delivered < flood, "the bus dropped the slow subscription");

    let mut late = harness.client()?;
    let refused = late
        .call(
            "projection.subscribe",
            &harness.params(&json!({"since_event_id": oldest})),
        )
        .await?;
    assert_eq!(refused["error"]["code"], -32_008);
    let unknown = late
        .call(
            "projection.subscribe",
            &harness.params(&json!({"since_event_id": "state:999999999"})),
        )
        .await?;
    assert_eq!(unknown["error"]["code"], -32_008);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_route_filter_patches_only_the_keyed_task_and_ends_with_the_connection()
-> TestResult {
    let harness = Harness::new(Settings::new(writer_info()?))?;
    let key = format!("{PROJECT}-0002");
    let mut client = harness.client()?;
    let ack = client
        .call(
            "projection.subscribe",
            &harness.params(&json!({"route": "task.detail", "key": key})),
        )
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 0}));

    let state = harness.state().await?;
    commit(
        &state,
        vec![task(1, 0)?, task(2, 1)?, task(3, 0)?, run(1)?, task(2, 2)?],
    )
    .await?;
    commit(&state, vec![task(3, 1)?, task(2, 3)?]).await?;
    for step in 1..=3 {
        let frame = client.frame().await?;
        assert_eq!(frame["method"], "projection.patch");
        assert_eq!(frame["params"]["patch"]["key"], key.as_str());
        assert_eq!(frame["params"]["patch"]["kind"], "task.status");
        assert_eq!(frame["params"]["patch"]["data"]["status"], status(step));
    }
    assert!(client.quiet().await, "no frame for another Task or a Run");

    // Each live subscription holds the one weak handle on the bus.
    assert_eq!(Arc::weak_count(state.bus()), 1);
    drop(client);
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while Arc::weak_count(state.bus()) != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the closed connection still holds its subscription"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_kinds_receives_only_the_named_record_kind() -> TestResult {
    let harness = Harness::new(Settings::new(writer_info()?))?;
    let mut client = harness.client()?;
    let ack = client
        .call(
            "projection.subscribe",
            &harness.params(&json!({"kinds": ["run.status"]})),
        )
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 0}));

    let state = harness.state().await?;
    commit(&state, vec![task(1, 0)?, run(1)?, task(2, 0)?]).await?;
    let frame = client.frame().await?;
    assert_eq!(frame["method"], "event.push");
    assert_eq!(frame["params"]["event"]["record"]["kind"], "run.status");
    assert!(client.quiet().await, "no frame for a task.status record");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_leaves_an_idle_repository_free_to_unload() -> TestResult {
    let mut settings = Settings::new(writer_info()?);
    settings.idle_drop = Duration::from_millis(100);
    let harness = Harness::new(settings)?;
    let mut client = harness.client()?;
    let ack = client
        .call("projection.subscribe", &harness.params(&json!({})))
        .await?;
    assert_eq!(ack["result"], json!({"ok": true, "backlog_count": 0}));

    // The writer stops with the subscription open, as a removal or a
    // handover of the repository needs.
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while !harness.hub.repos.loaded().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the subscription holds its repository loaded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(client.quiet().await);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_refuses_bad_selections_an_unregistered_cwd_and_a_call_outside_a_connection()
-> TestResult {
    let harness = Harness::new(Settings::new(writer_info()?))?;
    let mut client = harness.client()?;
    // A selection outside the closed sets is invalid; parameters that fail
    // the request type fail validation, as 0.7.4's reconnects answered.
    for (extra, code) in [
        (json!({"route": "backlog"}), -32_602),
        (json!({"key": "ABC-0001"}), -32_602),
        (json!({"kinds": ["no.such.kind"]}), -32_602),
        (json!({"scope_id": "ABC"}), -32_002),
        (json!({"unknown": true}), -32_002),
    ] {
        let refused = client
            .call("projection.subscribe", &harness.params(&extra))
            .await?;
        assert_eq!(refused["error"]["code"], code, "{extra}");
    }

    let stranger = tempfile::tempdir()?;
    let refused = client
        .call(
            "projection.subscribe",
            &json!({"cwd": fs::canonicalize(stranger.path())?}),
        )
        .await?;
    assert_eq!(refused["result"]["status"], "refused");
    let code: ErrorCode = serde_json::from_value(refused["result"]["errors"][0]["code"].clone())?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);

    let frame = json!({"jsonrpc": "2.0", "id": 1, "method": "projection.subscribe", "params": harness.params(&json!({}))});
    let outside = answer(&harness.hub, &serde_json::to_vec(&frame)?)
        .await
        .ok_or("a request with an id is answered")?;
    let outside: Value = serde_json::from_str(&outside)?;
    assert_eq!(outside["error"]["code"], -32_603);
    Ok(())
}
