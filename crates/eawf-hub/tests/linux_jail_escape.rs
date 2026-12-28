//! The Linux jail row test. The probe worker, started by the hub's own Run
//! launch inside the bubblewrap jail, makes rows L01 to L24 with L10b and
//! every row holds; with the jail off the negative-control rows fail; and
//! a Claude Run under `subscription` gets the saved token in its environment
//! and sees no login file, none of which the hub opens.
//!
//! Every row reaches the network through the hub's own egress proxy for
//! the Run and the relay the hub starts first in the jail; the Run's
//! `network.allow.run` grants the allowed host.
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
use std::sync::Arc;
use std::time::Duration;

use eawf_config::model::Provider;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::supervise::{Launcher, WorkerProgram, Workers};
use eawf_jail::Confinement;
use eawf_jail::env::HubEnv;
use eawf_layout::{Class, Env, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind, System, User};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::record::WriterInfo;
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use jail_rows::{
    ALLOWED_HOST, JAIL_OFF_FAILS, KILL_ROW, REFUSED_HOST, ROW_COUNT, Row, Targets, held_rows,
};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the fixture's main checkout has checked out.
const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

/// The one Task of the fixture.
const TASK: &str = "ABC-0001";

/// The first Run of a fresh fixture.
const FIRST_RUN: &str = "RUN-00000001";

/// How long a test waits for a Run's record.
const RECORD_WAIT: Duration = Duration::from_secs(180);

/// How long the kill row waits for the jailed sleeper to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// The variable naming the fixture root of the traced copy of the
/// credential row, which the untraced test sets for the copy it starts.
const TRACED_ROOT: &str = "LINUX_JAIL_ESCAPE_TRACED_ROOT";

/// The traced credential row's name, as the test harness filters it.
const TRACED_TEST: &str =
    "credential_row_subscription_passes_the_saved_token_and_the_hub_opens_no_login_file";

/// What the fixture's Claude token file holds.
const SAVED_TOKEN: &str = "row-saved-token";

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

/// Writes the operator home under `root`: both providers' stores and the
/// other credential folders the jail hides.
fn write_operator_home(root: &Path) -> TestResult {
    let home = operator_home(root);
    let files = [
        (claude_store(root), "{}"),
        (codex_store(root), "{}"),
        (home.join(".ssh").join("id"), "key"),
        (home.join(".aws").join("credentials"), "key"),
        (home.join(".config").join("gh").join("hosts.yml"), "key"),
        (home.join(".claude.json"), "{}"),
    ];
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
/// credential variables row L16 must not find, a Claude token no Run may
/// get, and an API key under `api_key`.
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
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        env.insert(name.into(), "row-l16".into());
    }
    if login == Login::ApiKey {
        env.insert("ANTHROPIC_API_KEY".into(), "row-credential".into());
    }
    env
}

/// A hub over one managed repository `ABC` holding the Task `ABC-0001`,
/// whose Runs launch the probe worker under `confinement` through the
/// hub's relay, with `network.allow.run` granting the allowed host, the
/// operator home under the fixture root, a sibling worktree and another
/// repository beside it.
struct Fixture {
    repo: Repo,
    targets: Targets,
    hub: Arc<Hub>,
    plan: PathBuf,
}

impl Fixture {
    async fn new(
        root: &Path,
        confinement: Confinement,
        login: Login,
    ) -> Result<Self, Box<dyn Error>> {
        Self::with(root, confinement, login, |_, _| Ok(())).await
    }

    /// [`Fixture::new`] with the workers changed by `adjust` before the hub
    /// starts, which also gets a folder every jail shows.
    async fn with(
        root: &Path,
        confinement: Confinement,
        login: Login,
        adjust: impl FnOnce(&mut Workers, &Path) -> TestResult,
    ) -> Result<Self, Box<dyn Error>> {
        Self::at(root, &root.join("hub"), confinement, login, adjust).await
    }

    /// [`Fixture::with`] with the hub home at `home`.
    async fn at(
        root: &Path,
        home: &Path,
        confinement: Confinement,
        login: Login,
        adjust: impl FnOnce(&mut Workers, &Path) -> TestResult,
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
        // so the probe runs from a copy in the checkout; the hub binds the
        // relay into the jail at its own path.
        let bin = main.join("probe");
        fs::create_dir_all(&bin)?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        let profile = eawfd.parent().ok_or("eawfd has no folder")?;
        let probe = bin.join("eawf-jail-probe");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-probe", profile)?,
            &probe,
        )?;
        let relay = eawf_testkit::binary::sibling("eawf-jail-relay", profile)?;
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
        fs::create_dir_all(home)?;
        registry.write(&home.join(REGISTRY_FILE))?;

        let instance = Instance::parse("test-jail-rows")?;
        let identity = Identity::running(instance.clone(), home.to_path_buf());
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", home)].into_iter().collect::<Env>(),
            home: operator_home(root),
        };
        let env = hub_env(login);
        let runtime_dir = env.get(OsStr::new("XDG_RUNTIME_DIR")).map(PathBuf::from);
        let mut workers = Workers::new(&identity, &user, env);
        fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
        fs::write(
            &workers.user_config,
            format!(
                "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"{}\"\n\
                 [network.allow]\nrun = [\"{ALLOWED_HOST}\"]\n",
                login.name()
            ),
        )?;
        fs::write(&workers.claude_token, SAVED_TOKEN)?;
        let claude_token = workers.claude_token.clone();
        workers.launcher = Launcher::Program(WorkerProgram {
            program: probe.into_os_string(),
            args: vec![plan.clone().into_os_string()],
            folders: Vec::new(),
            contract: None,
        });
        workers.confinement = confinement;
        workers.relay = relay;
        workers.certified = vec![Provider::Claude];
        adjust(&mut workers, &bin)?;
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
            claude_token,
            runtime_dir,
            tmp_name: format!("eawf-jail-row-{}", std::process::id()),
            main,
        };
        let fixture = Self {
            repo,
            targets,
            hub,
            plan,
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

    /// Writes the probe's plan: say hello with `login`, make `rows`, then
    /// report, or leave `sleep <seconds>` behind for the kill row when
    /// `linger` holds the seconds. The probe starts no relay of its own.
    fn write_plan(&self, rows: &[Row], login: Login, linger: Option<u64>) -> TestResult {
        let plan = json!({
            "auth_source": login.name(),
            "results": self.results_file(),
            "relay": null,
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
        assert_eq!(run, FIRST_RUN, "a fresh fixture starts the first Run");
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
        for (row, held) in rows.iter().zip(held_rows(&self.targets, rows, &results)) {
            let exit = results.get(row.id);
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
    write_operator_home(&root)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::Subscription).await?;
    let rows = jail_rows::rows(&fixture.targets);
    let linger = 900_000 + u64::from(std::process::id());
    fixture.write_plan(&rows, Login::Subscription, Some(linger))?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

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

    // A row carries no host: L14's tunnel is the one allow of a granted
    // host, and L15's refusal the one default deny of a web host.
    let decisions: Vec<(Value, Value, Value)> = fixture
        .of("sandbox_decision", &run)?
        .into_iter()
        .filter(|row| row["class"] == "egress")
        .map(|row| {
            (
                row["decision"].clone(),
                row["rule_id"].clone(),
                row["target_class"].clone(),
            )
        })
        .collect();
    let count = |decision: &str, rule: &str, class: &str| {
        decisions
            .iter()
            .filter(|row| **row == (json!(decision), json!(rule), json!(class)))
            .count()
    };
    assert_eq!(
        count("allow", "egress.allow_list", "granted"),
        1,
        "the Run's proxy tunnelled row L14 to {ALLOWED_HOST}: {decisions:?}"
    );
    assert_eq!(
        count("deny", "egress.default_deny", "web"),
        1,
        "the Run's proxy refused row L15 to {REFUSED_HOST}: {decisions:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn run_works_at_the_path_it_is_told_when_the_worktrees_folder_is_a_link() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::Subscription).await?;
    let worktree = &fixture.targets.worktree;
    let trees = worktree.parent().ok_or("no parent")?;
    fs::rename(trees, root.join("disk"))?;
    std::os::unix::fs::symlink(root.join("disk"), trees)?;
    let rows = [Row {
        id: "linked-worktrees",
        allowed: true,
        script: format!(
            "[ \"$(pwd)\" = '{0}' ] && cd '{0}' && echo work > made && git status --short",
            worktree.display()
        ),
    }];
    fixture.write_plan(&rows, Login::Subscription, None)?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(fixture.failing(&rows)?, Vec::<&str>::new());
    let made = root.join("disk").join(TASK.to_lowercase()).join("made");
    assert_eq!(fs::read_to_string(made)?, "work\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap, the user's systemd and network access"]
async fn jail_off_fails_exactly_the_negative_control_rows() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let fixture = Fixture::new(&root, Confinement::Off, Login::Subscription).await?;
    let rows: Vec<Row> = jail_rows::rows(&fixture.targets)
        .into_iter()
        .filter(|row| JAIL_OFF_FAILS.contains(&row.id))
        .collect();
    fixture.write_plan(&rows, Login::Subscription, None)?;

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
/// under `root`: the worker has the saved token, no store is visible, and
/// the hello names `subscription`.
async fn subscription_credential_row(root: &Path) -> TestResult {
    let fixture = Fixture::new(root, Confinement::Jail, Login::Subscription).await?;
    let rows = jail_rows::credential_rows(SAVED_TOKEN, &claude_store(root), &codex_store(root));
    fixture.write_plan(&rows, Login::Subscription, None)?;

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
async fn credential_row_subscription_passes_the_saved_token_and_the_hub_opens_no_login_file()
-> TestResult {
    if let Some(root) = std::env::var_os(TRACED_ROOT) {
        return subscription_credential_row(Path::new(&root)).await;
    }
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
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
async fn credential_row_api_key_shows_no_token_and_no_store_file() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::ApiKey).await?;
    let rows = jail_rows::api_key_rows(&claude_store(&root), &codex_store(&root));
    fixture.write_plan(&rows, Login::ApiKey, None)?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(fixture.hello_auth(&run)?, "api_key");
    assert_eq!(
        fixture.failing(&rows)?,
        Vec::<&str>::new(),
        "no token and no store file is visible"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn credential_row_hides_a_hub_home_inside_the_main_checkout() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let home = root.join("ABC").join("data").join("hub");
    let fixture = Fixture::at(
        &root,
        &home,
        Confinement::Jail,
        Login::Subscription,
        |_, _| Ok(()),
    )
    .await?;
    let row = |id, allowed, script: String| Row {
        id,
        allowed,
        script,
    };
    let shown = home.display();
    let rows = [
        row(
            "token_file",
            false,
            format!("cat '{shown}/claude-token' || grep -rs '{SAVED_TOKEN}' '{shown}'"),
        ),
        row(
            "hub_home",
            false,
            format!(
                "test -e '{shown}/{REGISTRY_FILE}' || test -e '{shown}/runs/ABC-{FIRST_RUN}/home'"
            ),
        ),
        row("hub_home_write", false, format!("echo x > '{shown}/made'")),
        row(
            "checkout",
            true,
            format!("cat '{}'", fixture.targets.main.join("README").display()),
        ),
        row(
            "run_folders",
            true,
            "echo x > made && echo x > \"$HOME/made\" && echo x > /tmp/made".to_owned(),
        ),
    ];
    fixture.write_plan(&rows, Login::Subscription, None)?;

    let run = fixture.run().await?;
    let ended = fixture.ended(&run).await?;

    assert_eq!(ended["status"], "COMPLETED", "{ended}");
    assert_eq!(fixture.failing(&rows)?, Vec::<&str>::new());
    assert!(!home.join("made").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn credential_row_without_a_saved_token_refuses_the_run() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let fixture = Fixture::new(&root, Confinement::Jail, Login::Subscription).await?;
    fs::remove_file(&fixture.targets.claude_token)?;

    let answer = fixture.dispatch().await?;

    assert_eq!(answer["status"], "refused", "{answer}");
    let errors = answer["errors"].as_array().ok_or("no errors")?;
    assert_eq!(errors.len(), 1, "{answer}");
    assert_eq!(errors[0]["code"], "login_missing", "{answer}");
    assert!(
        errors[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("eawf setup --claude-token")),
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

/// What a fake `claude` starts with: it answers `claude auth status` with
/// the plan login.
const SIGNED_IN: &str =
    "[ \"$1 $2\" = 'auth status' ] && { echo '{\"authMethod\":\"oauth_token\"}'; exit 0; }\n";

/// Writes the shell script `body` as the executable `name` in `folder`.
fn script(folder: &Path, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let path = folder.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(fs::canonicalize(path)?)
}

/// Makes the Runs of `workers` start `claude -p`, played by the shell
/// script `body` in the folder `bin`, recorded as a certified version.
fn on_claude_p(workers: &mut Workers, bin: &Path, body: &str) -> TestResult {
    use std::io::Write as _;

    let claude = script(bin, "claude", &format!("{SIGNED_IN}{body}"))?;
    let file = fs::metadata(&claude)?;
    let modified = file.modified()?.duration_since(std::time::UNIX_EPOCH)?;
    let certified = json!({"certified": [{
        "program": claude,
        "version": "0.0.0",
        "len": file.len(),
        "modified_ns": u64::try_from(modified.as_nanos())?,
        "probed_at": "2026-01-01T00:00:00Z",
    }]});
    fs::write(&workers.certifications, certified.to_string())?;
    fs::OpenOptions::new()
        .append(true)
        .open(&workers.user_config)?
        .write_all(b"[providers.claude]\ndriver = \"cli\"\n")?;
    let path = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])?;
    workers.env.insert("PATH".into(), path);
    workers.launcher = Launcher::Drivers;
    Ok(())
}

/// Waits for the file `path`.
async fn made(path: &Path) -> TestResult {
    let deadline = tokio::time::Instant::now() + RECORD_WAIT;
    while !path.exists() {
        if tokio::time::Instant::now() > deadline {
            return Err(format!("{} was not made", path.display()).into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

impl Fixture {
    /// Cancels `run`; returns how long its end took.
    async fn cancel(&self, run: &str) -> Result<Duration, Box<dyn Error>> {
        let asked = std::time::Instant::now();
        let cancelled = self
            .call(
                "runtime.run.control.request",
                json!({"run": run, "control": "cancel", "idempotency_key": "cancel"}),
            )
            .await?;
        let took = asked.elapsed();
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        assert_eq!(self.ended(run).await?["status"], "CANCELLED");
        Ok(took)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn cancel_sends_sigterm_to_the_jailed_claude_alone() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let recorded = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-p")
        .join("plan-login-init.jsonl");
    let opening: Vec<String> = fs::read_to_string(recorded)?
        .lines()
        .take(2)
        .map(str::to_owned)
        .collect();
    // A child of claude's, and one whose parent ended, which the jail's first
    // process adopts; each notes a SIGTERM of its own.
    let bystander = "\
        trap ': > astray; exit' TERM\n\
        : > \"bystander-$1\"\n\
        while :; do sleep 0.05; done\n";
    let body = "\
        here=$(dirname \"$0\")\n\
        trap ': > terminated; exit 143' TERM\n\
        \"$here/bystander\" child < /dev/null > /dev/null &\n\
        (\"$here/bystander\" orphan < /dev/null > /dev/null &)\n\
        IFS= read -r prompt\n\
        cat \"$here/opening.jsonl\"\n\
        : > started\n\
        cat > /dev/null\n\
        while :; do sleep 0.05; done\n";
    let fixture = Fixture::with(
        &root,
        Confinement::Jail,
        Login::Subscription,
        |workers, bin| {
            fs::write(bin.join("opening.jsonl"), opening.join("\n") + "\n")?;
            script(bin, "bystander", bystander)?;
            on_claude_p(workers, bin, body)
        },
    )
    .await?;
    let tree = fixture.targets.worktree.clone();
    let run = fixture.run().await?;
    for mark in ["started", "bystander-child", "bystander-orphan"] {
        made(&tree.join(mark)).await?;
    }

    fixture.cancel(&run).await?;

    assert!(
        tree.join("terminated").exists(),
        "claude's own SIGTERM handler ran"
    );
    assert!(!tree.join("astray").exists(), "no other process got it");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs /usr/bin/bwrap and the user's systemd"]
async fn cancel_before_the_relay_started_claude_waits_for_the_kill() -> TestResult {
    let (_dir, root) = fixture_root()?;
    write_operator_home(&root)?;
    let fixture = Fixture::with(
        &root,
        Confinement::Jail,
        Login::Subscription,
        |workers, bin| {
            on_claude_p(workers, bin, "exit 1\n")?;
            // A relay that has not started its program: it has no child.
            workers.relay = script(
                bin,
                "idle-relay",
                "shift 3\n\
                 [ \"$2 $3\" = 'auth status' ] && exec \"$@\"\n\
                 : > started\n\
                 exec sleep 600\n",
            )?;
            Ok(())
        },
    )
    .await?;
    let tree = fixture.targets.worktree.clone();
    let run = fixture.run().await?;
    made(&tree.join("started")).await?;

    let took = fixture.cancel(&run).await?;

    assert!(
        took >= Duration::from_secs(10),
        "the jail was ended early, after {took:?}"
    );
    Ok(())
}
