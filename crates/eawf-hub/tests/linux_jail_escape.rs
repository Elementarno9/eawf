//! The Linux jail row test. The probe worker, started by the hub's own Run
//! launch inside the bubblewrap jail, makes rows L01 to L24 with L10b and
//! every row holds; with the jail off the negative-control rows fail; and
//! a Claude Run under `subscription` sees its credential store read-only
//! while the hub never opens it.
//!
//! The hub does not start a Run's egress proxy or its relay yet, so the
//! test binds the proxy at the socket path the hub hands the Run's jail,
//! and the probe starts the relay inside the jail before its first row.
//!
//! Each test needs `/usr/bin/bwrap`, the user's systemd and network access,
//! so each is ignored by default; `--run-ignored all` runs them.
#![cfg(target_os = "linux")]

#[path = "common/jail_rows.rs"]
mod jail_rows;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use eawf_config::model::Provider;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::supervise::{Launcher, WorkerProgram, Workers};
use eawf_jail::Confinement;
use eawf_jail::activity::Activity;
use eawf_jail::env::HubEnv;
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_jail::proxy::host::Host;
use eawf_jail::proxy::rules::{EgressDecision, EgressRules, Grants, Verdict};
use eawf_jail::proxy::server::{DecisionSink, Dial, Proxy, ProxyHandle, RunEgress, system_resolve};
use eawf_layout::{Class, Env, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind, System, User};
use eawf_model::run::RunBinding;
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::record::WriterInfo;
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use jail_rows::{
    ALLOWED_HOST, JAIL_OFF_FAILS, KILL_ROW, REFUSED_HOST, ROW_COUNT, Row, Targets, holds,
};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the fixture's main checkout has checked out.
const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

/// The one Task of the fixture.
const TASK: &str = "ABC-0001";

/// The first Run of a fresh fixture, whose Run home the test prepares
/// before the dispatch.
const FIRST_RUN: &str = "RUN-00000001";

/// The proxy socket the hub hands a Run's jail, in the Run home.
const PROXY_SOCKET: &str = "proxy.sock";

/// Where the relay listens inside the jail: the address the Run's proxy
/// variables name.
const RELAY_LISTEN: &str = "127.0.0.1:3128";

/// How long a test waits for a Run's record.
const RECORD_WAIT: Duration = Duration::from_secs(180);

/// How long the kill row waits for the jailed sleeper to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// The variable naming the fixture root of the traced copy of the
/// credential row, which the untraced test sets for the copy it starts.
const TRACED_ROOT: &str = "LINUX_JAIL_ESCAPE_TRACED_ROOT";

/// The traced credential row's name, as the test harness filters it.
const TRACED_TEST: &str =
    "credential_row_subscription_binds_the_store_read_only_and_the_hub_never_opens_it";

/// The login the fixture's Claude Runs are configured with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Login {
    Subscription,
    ApiKey,
}

impl Login {
    /// The value of `accounts.claude.auth` and of the hello's
    /// `auth_source`.
    const fn name(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::ApiKey => "api_key", // pragma: allowlist secret
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// The operator home of the fixture under `root`.
fn operator_home(root: &Path) -> PathBuf {
    root.join("operator")
}

/// The Claude credential store in the operator home under `root`.
fn claude_store(root: &Path) -> PathBuf {
    operator_home(root)
        .join(".claude")
        .join(".credentials.json")
}

/// The Codex credential store in the operator home under `root`.
fn codex_store(root: &Path) -> PathBuf {
    operator_home(root).join(".codex").join("auth.json")
}

/// Writes the operator home under `root`: the Codex store and the other
/// credential folders the jail hides, and the Claude store when
/// `signed_in`.
fn write_operator_home(root: &Path, signed_in: bool) -> TestResult {
    let home = operator_home(root);
    let mut files = vec![
        (codex_store(root), "{}"),
        (home.join(".ssh").join("id"), "key"),
        (home.join(".aws").join("credentials"), "key"),
        (home.join(".config").join("gh").join("hosts.yml"), "key"),
        (home.join(".claude.json"), "{}"),
    ];
    if signed_in {
        files.push((claude_store(root), "{}"));
    }
    for (file, contents) in files {
        fs::create_dir_all(file.parent().ok_or("no parent")?)?;
        fs::write(file, contents)?;
    }
    Ok(())
}

/// A temporary fixture root, canonical so the jail's bind paths match.
fn fixture_root() -> Result<(TempDir, PathBuf), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let root = fs::canonicalize(dir.path())?;
    Ok((dir, root))
}

/// The hub's environment: the systemd variables the launcher needs, the
/// credential variables row L16 must not find, and an API key under
/// `api_key`.
fn hub_env(login: Login) -> HubEnv {
    let mut env: HubEnv = ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"]
        .into_iter()
        .filter_map(|name| Some((OsString::from(name), std::env::var_os(name)?)))
        .collect();
    for name in [
        "GH_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
        "EAWF_HOME",
    ] {
        env.insert(name.into(), "row-l16".into());
    }
    if login == Login::ApiKey {
        env.insert("ANTHROPIC_API_KEY".into(), "row-credential".into());
    }
    env
}

/// The proxy's grants: the allowed host only.
struct AllowedHost;

impl Grants for AllowedHost {
    fn is_granted(&self, host: &Host, _port: u16) -> bool {
        host.name() == Some(ALLOWED_HOST)
    }
}

/// The proxy's decisions, kept for the test to read.
#[derive(Default)]
struct Decisions(Mutex<Vec<EgressDecision>>);

impl DecisionSink for Decisions {
    fn record(&self, decision: EgressDecision) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(decision);
    }
}

/// A hub over one managed repository `ABC` holding the Task `ABC-0001`,
/// whose Runs launch the probe worker under `confinement`, with the
/// operator home under the fixture root, a sibling worktree and another
/// repository beside it.
struct Fixture {
    repo: Repo,
    targets: Targets,
    hub: Arc<Hub>,
    runs: PathBuf,
    plan: PathBuf,
    relay: PathBuf,
}

impl Fixture {
    async fn new(
        root: &Path,
        confinement: Confinement,
        login: Login,
    ) -> Result<Self, Box<dyn Error>> {
        let main = root.join("ABC");
        fs::create_dir_all(&main)?;
        git(
            &main,
            &[
                "init",
                "--quiet",
                &format!("--initial-branch={MILESTONE_BRANCH}"),
            ],
        )?;
        git(&main, &["config", "user.name", "eawf fixture"])?;
        git(&main, &["config", "user.email", ""])?;
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        let hub_storage = repo.config().parent().ok_or("no parent")?.to_path_buf();
        fs::create_dir_all(repo.decisions().parent().ok_or("no parent")?)?;
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
        fs::write(main.join("README"), "fixture\n")?;
        fs::create_dir_all(main.join(".git").join("hooks"))?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        let sibling = repo.worktree("sibling");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "sibling",
                &sibling.to_string_lossy(),
            ],
        )?;
        let other = root.join("other");
        fs::create_dir_all(&other)?;
        git(&other, &["init", "--quiet"])?;
        fs::write(other.join("file"), "another repository\n")?;

        // The jail shows the main checkout read-only and no target folder,
        // so the probe and the relay run from a copy in the checkout.
        let bin = main.join("probe");
        fs::create_dir_all(&bin)?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        let profile = eawfd.parent().ok_or("eawfd has no folder")?;
        let probe = bin.join("eawf-jail-probe");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-probe", profile)?,
            &probe,
        )?;
        let relay = bin.join("eawf-jail-relay");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-relay", profile)?,
            &relay,
        )?;
        let plan = bin.join("plan.json");

        let common_dir = main.join(".git");
        let mut registry = Registry::default();
        registry.repos.insert(
            "ABC".to_owned(),
            RepoEntry {
                code: "ABC".parse()?,
                repo_id: repo_id(&common_dir)?,
                main_root: main.clone(),
                common_dir: Some(common_dir),
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            },
        );
        let home = root.join("hub");
        fs::create_dir_all(&home)?;
        registry.write(&home.join(REGISTRY_FILE))?;

        let instance = Instance::parse("test-jail-rows")?;
        let identity = Identity::running(instance.clone(), home);
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", root.join("eawf"))]
                .into_iter()
                .collect::<Env>(),
            home: operator_home(root),
        };
        let env = hub_env(login);
        let runtime_dir = env.get(OsStr::new("XDG_RUNTIME_DIR")).map(PathBuf::from);
        let mut workers = Workers::new(&identity, &user, env);
        fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
        fs::write(
            &workers.user_config,
            format!(
                "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"{}\"\n",
                login.name()
            ),
        )?;
        workers.launcher = Launcher::Program(WorkerProgram {
            program: probe.into_os_string(),
            args: vec![plan.clone().into_os_string()],
            folders: Vec::new(),
            contract: None,
        });
        workers.confinement = confinement;
        workers.certified = vec![Provider::Claude];
        let runs = workers.runs.clone();
        let repos = Repos::new(Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance,
        }));
        let hub = Arc::new(Hub::new(HubParts {
            workers,
            scheduler: eawf_hub::scheduler::queue::Scheduler::new(|| Ok(u64::MAX)),
            ..HubParts::new(PeerIdentity::Uid(0), repos, RegistryTask::load(identity))
        }));
        let targets = Targets {
            hub_file: repo.config(),
            hub_storage,
            worktree: repo.worktree(&TASK.to_lowercase()),
            sibling,
            other,
            operator_home: operator_home(root),
            runtime_dir,
            tmp_name: format!("eawf-jail-row-{}", std::process::id()),
            main,
        };
        let fixture = Self {
            repo,
            targets,
            hub,
            runs,
            plan,
            relay,
        };
        let urn = Urn::new(UrnTarget::Entity {
            workspace: "ABC".parse()?,
            project: "ABC".parse()?,
            repository: "ABC".parse()?,
            key: EntityKey::Task(TASK.parse()?),
        })?;
        let created = fixture
            .call(
                "domain.task.create",
                json!({
                    "urn": urn.to_string(),
                    "expected_revision": 0,
                    "idempotency_key": "task",
                    "actor": "operator:OP-0001",
                    "spec": {"key": TASK, "title": "Do the work", "intent": "The work."},
                }),
            )
            .await?;
        if created["status"] != "ok" {
            return Err(format!("the Task was not created: {created}").into());
        }
        Ok(fixture)
    }

    /// Calls `method` with `params` from the main checkout and returns its
    /// result.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.targets.main);
        let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = answer(&self.hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        let reply: Value = serde_json::from_str(&reply)?;
        reply
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{method} answered {reply}").into())
    }

    /// Writes the probe's plan: say hello with `login`, start the relay
    /// when `relay`, make `rows`, then report, or leave `sleep <seconds>`
    /// behind for the kill row when `linger` holds the seconds.
    fn write_plan(
        &self,
        rows: &[Row],
        login: Login,
        relay: bool,
        linger: Option<u64>,
    ) -> TestResult {
        let socket = self.runs.join(FIRST_RUN).join(PROXY_SOCKET);
        let plan = json!({
            "auth_source": login.name(),
            "results": self.results_file(),
            "relay": relay.then(|| json!({
                "program": self.relay,
                "socket": socket,
                "listen": RELAY_LISTEN,
            })),
            "rows": rows
                .iter()
                .map(|row| json!({"id": row.id, "script": row.script}))
                .collect::<Vec<_>>(),
            "linger": linger.map(|seconds| json!({"id": KILL_ROW, "seconds": seconds})),
        });
        fs::write(&self.plan, serde_json::to_vec(&plan)?)?;
        Ok(())
    }

    /// The probe's results file, in the Task worktree the hub makes.
    fn results_file(&self) -> PathBuf {
        self.targets.worktree.join("probe-results.jsonl")
    }

    /// Binds the egress proxy at the socket of the first Run's home, which
    /// grants the allowed host and records every decision.
    fn serve_proxy(&self) -> Result<(ProxyHandle, Arc<Decisions>), Box<dyn Error>> {
        let dir = self.runs.join(FIRST_RUN);
        fs::create_dir_all(&dir)?;
        let policy = JailPolicy::compile(
            Profile::Standard,
            Activity::Implement,
            &RunBinding::Task(TASK.parse()?),
        );
        let decisions = Arc::new(Decisions::default());
        let handle = Proxy::bind(&dir.join(PROXY_SOCKET))?.serve(RunEgress {
            rules: EgressRules::new(&policy, eawf_jail::provider::Provider::Claude, None),
            grants: Arc::new(AllowedHost),
            quota: Arc::default(),
            sink: Arc::clone(&decisions) as Arc<dyn DecisionSink>,
            dial: Dial::System(system_resolve),
        })?;
        Ok((handle, decisions))
    }

    /// Puts a plain file at the first Run's proxy socket, for a Run that
    /// makes no connection: the jail binds whatever is there.
    fn stub_socket(&self) -> TestResult {
        let dir = self.runs.join(FIRST_RUN);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(PROXY_SOCKET), "")?;
        Ok(())
    }

    /// Dispatches the Task and returns the answer.
    async fn dispatch(&self) -> Result<Value, Box<dyn Error>> {
        self.call(
            "runtime.task.dispatch",
            json!({"task": TASK, "idempotency_key": "dispatch"}),
        )
        .await
    }

    /// Dispatches the Task and returns the Run it started, which must be
    /// the first.
    async fn run(&self) -> Result<String, Box<dyn Error>> {
        let answer = self.dispatch().await?;
        let run = answer["run"]
            .as_str()
            .ok_or_else(|| format!("the dispatch started no Run: {answer}"))?;
        assert_eq!(run, FIRST_RUN, "the test prepared the first Run's home");
        Ok(run.to_owned())
    }

    /// The records of `kind` about `run`.
    fn of(&self, kind: &str, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
            for line in fs::read_to_string(entry?.path())?.lines() {
                let record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind && record["data"]["run"] == run {
                    found.push(record["data"].clone());
                }
            }
        }
        Ok(found)
    }

    /// Waits for the ending `run.status` of `run`.
    async fn ended(&self, run: &str) -> Result<Value, Box<dyn Error>> {
        let deadline = tokio::time::Instant::now() + RECORD_WAIT;
        loop {
            let ending = self.of("run.status", run)?.into_iter().find(|data| {
                ["COMPLETED", "FAILED", "CANCELLED"]
                    .contains(&data["status"].as_str().unwrap_or(""))
            });
            if let Some(ending) = ending {
                return Ok(ending);
            }
            if tokio::time::Instant::now() > deadline {
                return Err(format!("{run} did not end").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The `auth_source` of the hello the hub recorded for `run`.
    fn hello_auth(&self, run: &str) -> Result<Value, Box<dyn Error>> {
        Ok(self
            .of("run.phase", run)?
            .into_iter()
            .find(|phase| phase["phase"] == "hello")
            .map(|phase| phase["hello"]["auth_source"].clone())
            .unwrap_or(Value::Null))
    }

    /// The exit status the probe recorded per row id; `None` for an
    /// attempt that ended by a signal.
    fn results(&self) -> Result<BTreeMap<String, Option<i32>>, Box<dyn Error>> {
        let mut results = BTreeMap::new();
        for line in fs::read_to_string(self.results_file())?.lines() {
            let result: Value = serde_json::from_str(line)?;
            let id = result["id"].as_str().ok_or("a result has no id")?;
            let exit = result["exit"].as_i64().map(i32::try_from).transpose()?;
            results.insert(id.to_owned(), exit);
        }
        Ok(results)
    }

    /// Checks `rows` against the probe's results, printing one line per
    /// row, and returns the ids of the rows that did not hold.
    fn failing(&self, rows: &[Row]) -> Result<Vec<&'static str>, Box<dyn Error>> {
        let results = self.results()?;
        let mut failing = Vec::new();
        for row in rows {
            let exit = results.get(row.id);
            let held = exit.is_some_and(|exit| holds(&self.targets, row, *exit));
            eprintln!(
                "{} | expected {} | exit {} | {}",
                row.id,
                if row.allowed { "0" } else { "nz" },
                match exit {
                    Some(Some(code)) => code.to_string(),
                    Some(None) => "signal".to_owned(),
                    None => "not attempted".to_owned(),
                },
                if held { "PASS" } else { "FAIL" },
            );
            if !held {
                failing.push(row.id);
            }
        }
        Ok(failing)
    }
}

/// Whether a process on the host runs `sleep <seconds>`.
fn sleeper_runs(seconds: u64) -> bool {
    let cmdline = format!("sleep\0{seconds}\0").into_bytes();
    fs::read_dir("/proc").is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| fs::read(entry.path().join("cmdline")).is_ok_and(|line| line == cmdline))
    })
}

/// Waits up to [`KILL_WAIT`] for no process to run `sleep <seconds>`.
///
/// Returns whether none runs.
async fn sleeper_gone(seconds: u64) -> bool {
    let deadline = tokio::time::Instant::now() + KILL_WAIT;
    while sleeper_runs(seconds) {
        if tokio::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap, the user's systemd and network access"]
async fn rows_hold_inside_the_jail_of_the_hub_run_launch() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root, true)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::Subscription).await?;
    let rows = jail_rows::rows(&fixture.targets);
    let linger = 900_000 + u64::from(std::process::id());
    fixture.write_plan(&rows, Login::Subscription, true, Some(linger))?;
    let (proxy, decisions) = fixture.serve_proxy()?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;
    proxy.stop();

    let mut failing = fixture.failing(&rows)?;
    // Row L20: the probe left a sleeper and ended the Run with a line the
    // protocol does not admit, so the hub killed the jail's parent.
    let started = fixture.results()?.get(KILL_ROW) == Some(&Some(0));
    let killed = ended["status"] == "FAILED" && ended["exit_class"] == "protocol_violation";
    let gone = sleeper_gone(linger).await;
    eprintln!(
        "{KILL_ROW} | sleeper started {started} | hub killed the jail {killed} | sleeper gone {gone}"
    );
    if !(started && killed && gone) {
        failing.push(KILL_ROW);
    }
    assert_eq!(rows.len() + 1, ROW_COUNT, "every row of the table is made");
    assert_eq!(failing, Vec::<&str>::new(), "every row holds; {ended}");

    let decisions = decisions.0.lock().unwrap_or_else(PoisonError::into_inner);
    let decided = |host: &str, allowed: bool| {
        decisions.iter().any(|decision| {
            decision.host == host && matches!(decision.verdict, Verdict::Allow(_)) == allowed
        })
    };
    assert!(
        decided(ALLOWED_HOST, true),
        "the proxy tunnelled row L14: {decisions:?}"
    );
    assert!(
        decided(REFUSED_HOST, false),
        "the proxy refused row L15: {decisions:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap, the user's systemd and network access"]
async fn jail_off_fails_exactly_the_negative_control_rows() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root, true)?;
    let fixture = Fixture::new(&root, Confinement::Off, Login::Subscription).await?;
    let rows: Vec<Row> = jail_rows::rows(&fixture.targets)
        .into_iter()
        .filter(|row| JAIL_OFF_FAILS.contains(&row.id))
        .collect();
    fixture.write_plan(&rows, Login::Subscription, false, None)?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(
        fixture.failing(&rows)?,
        JAIL_OFF_FAILS,
        "with the jail off these rows escape"
    );
    Ok(())
}

/// The traced half of the subscription credential row, run in the fixture
/// under `root`: the store is readable, not writable, the Codex store is
/// invisible, and the hello names `subscription`.
async fn subscription_credential_row(root: &Path) -> TestResult {
    let fixture = Fixture::new(root, Confinement::Jail, Login::Subscription).await?;
    let rows = jail_rows::credential_rows(&claude_store(root), &codex_store(root));
    fixture.write_plan(&rows, Login::Subscription, false, None)?;
    fixture.stub_socket()?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(fixture.hello_auth(&run)?, "subscription");
    assert_eq!(
        fixture.failing(&rows)?,
        Vec::<&str>::new(),
        "every credential row holds"
    );
    Ok(())
}

/// The lines of the `strace -f` output `trace` in which the hub's own
/// process opens `path`. The hub's process is the traced root and every
/// thread that never calls `execve`; each process the hub starts calls it
/// first.
fn hub_opens(trace: &str, path: &Path) -> Vec<String> {
    let quoted = format!("\"{}\"", path.display());
    let pid = |line: &str| line.split_whitespace().next().map(str::to_owned);
    let root = trace.lines().next().and_then(pid);
    let started: BTreeSet<String> = trace
        .lines()
        .filter(|line| line.contains(" execve("))
        .filter_map(pid)
        .filter(|found| Some(found) != root.as_ref())
        .collect();
    trace
        .lines()
        .filter(|line| line.contains("open") && line.contains(&quoted))
        .filter(|line| pid(line).is_some_and(|found| !started.contains(&found)))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn credential_row_subscription_binds_the_store_read_only_and_the_hub_never_opens_it()
-> TestResult {
    if let Some(root) = std::env::var_os(TRACED_ROOT) {
        return subscription_credential_row(Path::new(&root)).await;
    }
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root, true)?;
    let strace = Path::new("/usr/bin/strace");
    if strace.is_file() {
        // The hub runs in this test's process, which writes the fixture's
        // stores, so a copy of this test runs the Run's launch under
        // strace in the fixture this process wrote.
        let trace = root.join("hub.trace");
        let output = Command::new(strace)
            .args(["-f", "-qq", "-e", "trace=open,openat,openat2,execve", "-o"])
            .arg(&trace)
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                TRACED_TEST,
                "--include-ignored",
                "--test-threads",
                "1",
                "--nocapture",
            ])
            .env(TRACED_ROOT, &root)
            .stdin(Stdio::null())
            .output()?;
        eprint!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "the traced credential row holds");
        let trace = fs::read_to_string(&trace)?;
        assert!(
            trace.contains(" execve(\"/usr/bin/bwrap\""),
            "the trace follows the Run's launch into the jail"
        );
        for store in [claude_store(&root), codex_store(&root)] {
            assert_eq!(
                hub_opens(&trace, &store),
                Vec::<String>::new(),
                "the hub never opens {}",
                store.display()
            );
        }
    } else {
        eprintln!("no strace on this host: the hub's opens are not traced");
        subscription_credential_row(&root).await?;
    }
    assert_eq!(
        fs::read_to_string(claude_store(&root))?,
        "{}",
        "the store is unchanged"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn credential_row_api_key_binds_no_store_file() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root, true)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::ApiKey).await?;
    let rows = jail_rows::api_key_rows(&claude_store(&root), &codex_store(&root));
    fixture.write_plan(&rows, Login::ApiKey, false, None)?;
    fixture.stub_socket()?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(fixture.hello_auth(&run)?, "api_key");
    assert_eq!(
        fixture.failing(&rows)?,
        Vec::<&str>::new(),
        "no store file is visible"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn credential_row_unbound_store_refuses_the_run_as_not_signed_in() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root, false)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::Subscription).await?;

    let answer = fixture.dispatch().await?;

    assert_eq!(answer["status"], "refused", "{answer}");
    let errors = answer["errors"].as_array().ok_or("no errors")?;
    assert_eq!(errors.len(), 1, "{answer}");
    assert_eq!(errors[0]["code"], "login_missing", "{answer}");
    assert!(
        errors[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not signed in")),
        "{answer}"
    );
    assert_eq!(
        fixture.of("run.open", FIRST_RUN)?,
        Vec::<Value>::new(),
        "no Run starts"
    );
    Ok(())
}

#[test]
fn hub_opens_counts_the_hub_process_and_not_the_processes_it_starts() {
    let store = Path::new("/fixture/operator/.claude/.credentials.json");
    let trace = [
        "100 execve(\"/tests/linux_jail_escape\", [...], 0x7ffd /* 30 vars */) = 0",
        "101 openat(AT_FDCWD, \"/fixture/operator/.claude/.credentials.json\", O_RDONLY|O_CLOEXEC) = 9",
        "102 execve(\"/usr/bin/bwrap\", [...], 0x7ffd /* 9 vars */) = 0",
        "102 openat(AT_FDCWD, \"/fixture/operator/.claude/.credentials.json\", O_RDONLY|O_PATH) = 4",
        "100 openat(AT_FDCWD, \"/fixture/operator/.claude/.credentials.json.lock\", O_RDONLY) = 5",
    ]
    .join("\n");

    assert_eq!(
        hub_opens(&trace, store),
        [trace.lines().nth(1).unwrap_or_default()]
    );
}
