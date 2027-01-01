//! The Batch loop on a hub with scripted workers: a plan runs to its end, and
//! work that cannot land waits in the operator's checkout without touching it.
//!
//! Gates run on Linux only, and so do these tests. The jail is off, and a shell
//! script around the fake worker stands in for the Agent SDK worker. Each test
//! has one thread, so it can move the clock past the time until the next try.
#![cfg(target_os = "linux")]

use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use eawf_hub::bus::SUBSCRIBER_QUEUE;
use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{IDLE_DROP, RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::scheduler::batch::at_boot;
use eawf_hub::scheduler::queue::Scheduler;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::claude_sdk::Install;
use eawf_hub::worker::supervise::Workers;
use eawf_jail::Confinement;
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, LocalKind, Repo, RuntimeKind};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The Agent SDK version the made-up install has.
const SDK: &str = "0.3.354";

/// A user layer that sets the Claude login.
const CLAUDE: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n";

/// What [`CLAUDE`] gets for the first failure to open a question.
const ONCE: &str = "[approvals.fix_loop]\nmax_rounds = 1\n";

/// What [`CLAUDE`] gets for the session to start the workers.
const SESSION: &str = "[dispatch]\ndriver = \"session\"\n";

/// How long a step may take before its test fails.
const WAIT: Duration = Duration::from_secs(60);

/// More than the time until the loop tries again what was refused.
const PAST_RETRY: Duration = Duration::from_secs(31);

/// Long enough for a loop that is too eager to show it.
const QUIET: Duration = Duration::from_millis(700);

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let printed = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {printed}", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// An install of the Agent SDK worker in `base` whose worker is a shell
/// script. In an audit worktree it waits while `folder` has a file `hang`, then
/// plays its auditor, or the scene that its file `scene` names; with a file
/// `listen` it does nothing until it is cancelled, and with a file `limited` its
/// login is limited until a time that is over. In that of a Task it waits
/// while `folder` has a file `hold`, then writes the file of the Task and
/// reports it; with a file `idle` in `folder` it does nothing until it is
/// cancelled, and with a file `crash` it fails.
fn install(base: &Path, folder: &Path) -> Result<Install, Box<dyn Error>> {
    let bundle = base.join("worker-claude");
    let sdk_root = base.join("sdk");
    let installed = sdk_root.join(SDK);
    fs::create_dir_all(&bundle)?;
    let lock = serde_json::to_vec(&json!({
        "name": "worker-claude",
        "lockfileVersion": 3,
        "packages": {"node_modules/@anthropic-ai/claude-agent-sdk": {"version": SDK}},
    }))?;
    fs::write(bundle.join("package-lock.json"), &lock)?;
    let eawfd = PathBuf::from(env!("CARGO_BIN_EXE_eawfd"));
    let worker = eawf_testkit::binary::sibling("fake-worker", eawfd.parent().ok_or("no parent")?)?;
    fs::write(
        bundle.join("worker-claude.mjs"),
        format!(
            "task=$(basename \"$PWD\")\n\
             : > '{folder}/started-'\"$task\"\n\
             case \"$task\" in audit-*)\n\
             if [ -e '{folder}/listen' ]; then while read -r _; do :; done; exit; fi\n\
             while [ -e '{folder}/hang' ]; do sleep 0.02; done\n\
             if [ -e '{folder}/limited' ]; then\n\
             '{worker}' rate_limit < /dev/null | sed 's/\"resetsAt\":[0-9]*/\"resetsAt\":1000/'; exit 3; fi\n\
             if [ -e '{folder}/scene' ]; then exec '{worker}' \"$(cat '{folder}/scene')\"; fi\n\
             exec '{worker}' audit '{folder}';; esac\n\
             if [ -e '{folder}/idle' ]; then exec '{worker}' sleep; fi\n\
             if [ -e '{folder}/crash' ]; then exit 1; fi\n\
             while [ -e '{folder}/hold' ]; do sleep 0.02; done\n\
             echo \"$task\" > src/\"$task\"\n\
             exec '{worker}' work src/\"$task\"\n",
            folder = folder.display(),
            worker = worker.display(),
        ),
    )?;
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    for libc in ["", "-musl"] {
        let package =
            format!("node_modules/@anthropic-ai/claude-agent-sdk-linux-{arch}{libc}/claude");
        let claude = installed.join(package);
        fs::create_dir_all(claude.parent().ok_or("no parent")?)?;
        fs::write(claude, "")?;
    }
    fs::write(installed.join("package-lock.json"), &lock)?;
    Ok(Install {
        bundle: Some(bundle),
        sdk_root,
        node: PathBuf::from("/bin/sh"),
    })
}

/// A Task of a plan: its number, its Batch's number, the numbers of the Tasks
/// it depends on and the script of its one gate.
type Planned<'a> = (u32, u32, &'a [u32], &'a str);

/// A repository on the branch `feature/abc` and a hub that runs its Batches.
struct Fixture {
    root: TempDir,
    main: PathBuf,
    repo: Repo,
    hub: Arc<Hub>,
    state: Arc<RepoState>,
}

impl Fixture {
    /// A repository with no plan, under the user layer `layer`.
    async fn new(layer: &str) -> Result<Self, Box<dyn Error>> {
        Self::with(layer, IDLE_DROP).await
    }

    /// [`Fixture::new`] on a hub that closes a repository nobody asked for in
    /// `idle_drop`.
    async fn with(layer: &str, idle_drop: Duration) -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let main = base.join("main");
        fs::create_dir_all(main.join("src"))?;
        fs::create_dir_all(base.join("worker"))?;
        git(&main, &["init", "--quiet", "--initial-branch=feature/abc"])?;
        let hooks = main.join(".git/hooks");
        for (name, value) in [
            ("user.name", "eawf fixture"),
            ("user.email", ""),
            ("core.hooksPath", &*hooks.to_string_lossy()),
            // Git's own upkeep would change the repository under a test.
            ("maintenance.auto", "false"),
        ] {
            git(&main, &["config", name, value])?;
        }
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        let decisions = repo.decisions();
        fs::create_dir_all(decisions.parent().ok_or("no parent")?)?;
        fs::write(decisions, "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
        fs::write(main.join("src/a"), "before\n")?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "before the plan"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        fs::create_dir_all(base.join("hub"))?;
        Registry {
            repos: [("ABC".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&base.join("hub").join(REGISTRY_FILE))?;
        let hub = hub(&base, layer, idle_drop)?;
        let state = repo_for(&hub, &main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        Ok(Self {
            root,
            main,
            repo,
            hub,
            state,
        })
    }

    /// Applies a plan of `tasks` with `batches` Batches, and has the hub run
    /// them.
    async fn run(&self, batches: u32, tasks: &[Planned<'_>]) -> TestResult {
        let batches: Vec<u32> = (1..=batches).collect();
        self.apply(self.plan(1, &batches, tasks)?).await?;
        at_boot(&self.hub).await;
        Ok(())
    }

    /// The hub that takes over from this one on the same folder, which has
    /// not opened the repository yet.
    async fn restarted(self) -> Result<(TempDir, PathBuf, Repo, Arc<Hub>), Box<dyn Error>> {
        let Self {
            root,
            main,
            repo,
            hub: old,
            state,
        } = self;
        drop(state);
        old.repos.drain().await;
        drop(old);
        let hub = hub(&fs::canonicalize(root.path())?, CLAUDE, IDLE_DROP)?;
        Ok((root, main, repo, hub))
    }

    /// The plan `number` of `tasks`, which makes the Milestone of its number
    /// ACTIVE with the new Batches `batches`.
    fn plan(
        &self,
        number: u32,
        batches: &[u32],
        tasks: &[Planned<'_>],
    ) -> Result<Value, Box<dyn Error>> {
        let milestone = format!("MLS-{number:04}");
        let batches: Vec<Value> = batches
            .iter()
            .map(|number| {
                json!({
                    "key": format!("BAT-{number:04}"), "milestone": milestone,
                    "status": "PLANNED", "title": "b",
                })
            })
            .collect();
        let tasks: Vec<Value> = tasks
            .iter()
            .map(|(number, batch, on, gate)| {
                let on: Vec<String> = on.iter().map(|on| format!("ABC-{on:04}")).collect();
                json!({
                    "key": format!("ABC-{number:04}"), "title": "t", "kind": "feature",
                    "origin": null, "intent": "i", "depends_on": on, "status": "PLANNED",
                    "criteria": [{"id": "c1", "text": "the gate passes", "gate_ids": ["G-01"]}],
                    "write_claims": [format!("src/abc-{number:04}")],
                    "batch": format!("BAT-{batch:04}"),
                    "gates": [{"id": "G-01", "argv": ["sh", "-c", gate]}],
                })
            })
            .collect();
        Ok(json!({
            "plan": format!("PRV-{number:04}"),
            "milestone": {
                "key": milestone, "track": "TRK-CORE", "title": "m", "description": "",
                "status": "ACTIVE", "branch": "feature/abc",
                "base": git(&self.main, &["rev-parse", "HEAD"])?,
            },
            "batches": batches, "tasks": tasks, "cancelled": [],
        }))
    }

    async fn apply(&self, plan: Value) -> TestResult {
        self.write(Body::PlanApplied(serde_json::from_value(plan)?))
            .await?;
        // What the tests read of the index needs it.
        self.state.load_runs().await?;
        Ok(())
    }

    /// Writes a record of `body`.
    async fn write(&self, body: Body) -> TestResult {
        let actor = "hub".to_owned();
        self.state.submit(NewRecord { actor, body })?.await?;
        Ok(())
    }

    fn folder(&self) -> PathBuf {
        self.root.path().join("worker")
    }

    /// Has the auditor Run `number` of this fixture call `c1` of each of
    /// `tasks` by `outcome`.
    fn says(&self, number: u32, tasks: &[u32], outcome: &str) -> TestResult {
        let criteria: Vec<Value> = tasks
            .iter()
            .map(|task| {
                json!({
                    "task": format!("ABC-{task:04}"), "criterion": "c1", "outcome": outcome,
                    "evidence": "src:1",
                })
            })
            .collect();
        let summary = json!({"criteria": criteria, "findings": []}).to_string();
        // In one step, as an auditor may look for it now.
        let (new, file) = (
            self.folder().join("new"),
            self.folder().join(format!("summary-{number}")),
        );
        fs::write(&new, summary)?;
        Ok(fs::rename(new, file)?)
    }

    /// Has each worker wait before it does anything, until [`Self::release`].
    fn hold(&self) -> TestResult {
        Ok(fs::write(self.folder().join("hold"), "")?)
    }

    fn release(&self) -> TestResult {
        Ok(fs::remove_file(self.folder().join("hold"))?)
    }

    /// Has each auditor play `scene` of the fake worker.
    fn scene(&self, scene: &str) -> TestResult {
        Ok(fs::write(self.folder().join("scene"), scene)?)
    }

    /// Has each auditor wait before it does anything while the file this
    /// returns is there.
    fn hang(&self) -> Result<PathBuf, Box<dyn Error>> {
        let file = self.folder().join("hang");
        fs::write(&file, "")?;
        Ok(file)
    }

    /// Cancels the Run `run`.
    async fn cancel(&self, run: &str) -> TestResult {
        let cancel = json!({"run": run, "control": "cancel", "idempotency_key": "cancel"});
        self.call("runtime.run.control.request", cancel).await?;
        Ok(())
    }

    /// Runs a Batch of one Task whose auditor is cancelled at work, which holds
    /// the Batch, and returns the text of the notice. Another auditor would do
    /// its work.
    async fn held(&self) -> Result<String, Box<dyn Error>> {
        let listen = self.folder().join("listen");
        fs::write(&listen, "")?;
        self.run(1, &[(1, 1, &[], "true")]).await?;
        // Before that the cancel would stop its gates.
        let started = self.folder().join("started-audit-bat-0001");
        self.until("the auditor is at work", || Ok(started.exists()))
            .await?;
        fs::remove_file(listen)?;
        self.cancel("RUN-00000002").await?;
        self.notice("audit_held").await
    }

    /// Waits until no notice stands.
    async fn cleared(&self) -> TestResult {
        self.until("each notice is cleared", || Ok(self.notices()?.is_empty()))
            .await
    }

    /// Commits all changes of the main checkout.
    fn commit(&self, subject: &str) -> TestResult {
        git(&self.main, &["add", "--all"])?;
        git(&self.main, &["commit", "--quiet", "-m", subject])?;
        Ok(())
    }

    /// Waits until the worker of ABC-0001 is at work.
    async fn started(&self) -> TestResult {
        let file = self.folder().join("started-abc-0001");
        self.until("the worker starts", || Ok(file.exists())).await
    }

    /// Waits until `is_so`, which `what` names.
    async fn until(
        &self,
        what: &str,
        is_so: impl Fn() -> Result<bool, Box<dyn Error>>,
    ) -> TestResult {
        let deadline = std::time::Instant::now() + WAIT;
        while !is_so()? {
            if std::time::Instant::now() > deadline {
                let notices = self.notices()?;
                let steps = self.steps()?;
                return Err(format!("not so: {what}; {notices:?}; {steps:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Waits until a notice of the code `code` stands, and returns its text.
    async fn notice(&self, code: &str) -> Result<String, Box<dyn Error>> {
        let text = || -> Result<Option<String>, Box<dyn Error>> {
            let standing = self.notices()?;
            Ok(standing
                .into_iter()
                .find_map(|(of, text)| (of == code).then_some(text)))
        };
        self.until(code, || Ok(text()?.is_some())).await?;
        text()?.ok_or_else(|| "it is gone".into())
    }

    /// Waits until the hub asks the operator, and returns the question and what
    /// the status then says the Batch waits for. It asks once, however long the
    /// operator takes.
    async fn asked(&self) -> Result<(Value, Value), Box<dyn Error>> {
        let sets = || self.records("question.set");
        self.until("a question", || Ok(!sets()?.is_empty())).await?;
        past_retry().await;
        tokio::time::sleep(QUIET).await;
        let mut sets = sets()?;
        assert_eq!(sets.len(), 1, "{sets:?}");
        let mut status = self.status().await?;
        let (_, set) = &mut sets[0];
        Ok((
            set["questions"][0].take(),
            status["batch"]["waits_for"].take(),
        ))
    }

    /// The code and the text of each notice that stands.
    fn notices(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        self.state.read(|index| {
            let runs = index.runs_loaded().ok_or("the run stream is not read")?;
            let notices = index.notices(runs).values();
            Ok(notices
                .map(|notice| (notice.code.clone(), notice.text.clone()))
                .collect())
        })
    }

    /// The data of each record of `kind` in the logs, with its time, in order
    /// of that.
    fn records(&self, kind: &str) -> Result<Vec<(String, Value)>, Box<dyn Error>> {
        let mut found = Vec::new();
        for file in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
            for line in fs::read_to_string(file?.path())?.split_inclusive('\n') {
                // The writer may be in the middle of the last one.
                if !line.ends_with('\n') {
                    continue;
                }
                let mut record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind {
                    let at = record["at"].as_str().ok_or("no time")?.to_owned();
                    found.push((at, record["data"].take()));
                }
            }
        }
        found.sort_by(|(one, _), (other, _)| one.cmp(other));
        Ok(found)
    }

    /// The `landed` and `audited` steps, as the step's name and what it is
    /// about: a Task, or a Batch.
    fn steps(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        let mut found = Vec::new();
        for (_, step) in self.records("batch.step")? {
            let name = step["step"].as_str().ok_or("no step")?;
            if matches!(name, "landed" | "audited") {
                let about = step["task"].as_str().or(step["batch"].as_str());
                found.push((name.to_owned(), about.ok_or("about nothing")?.to_owned()));
            }
        }
        Ok(found)
    }

    /// The `ref` of each `landed` step, in order.
    fn landings(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let steps = self.records("batch.step")?.into_iter();
        Ok(steps
            .filter(|(_, step)| step["step"] == "landed")
            .map(|(_, mut step)| step["ref"].take())
            .collect())
    }

    /// How many records the logs hold.
    fn written(&self) -> Result<usize, Box<dyn Error>> {
        let mut records = 0;
        for file in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
            records += fs::read_to_string(file?.path())?.lines().count();
        }
        Ok(records)
    }

    /// How many Runs there are.
    fn runs(&self) -> Result<usize, Box<dyn Error>> {
        let rows = self.records("entity.created")?.into_iter();
        Ok(rows
            .filter(|(_, row)| row["entity"]["kind"] == "run")
            .count())
    }

    /// The answer to `operation` with `params`, for the repository.
    async fn call(&self, operation: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main);
        let hub = Arc::clone(&self.hub);
        let answer = self.hub.dispatch.call(operation, Call { hub, params });
        Ok(answer.await.map_err(|error| format!("{error:?}"))?)
    }

    /// The repository's part of `daemon.status`.
    async fn status(&self) -> Result<Value, Box<dyn Error>> {
        Ok(self.call("daemon.status", json!({})).await?["native"].take())
    }

    /// Waits until the Batch or Task `key` has the status `status`, by the
    /// index.
    async fn reaches(&self, key: &str, status: &str) -> TestResult {
        let now = || {
            self.state.read(|index| {
                let kind = if key.starts_with("BAT") {
                    eawf_hub::index::EntityKind::Batch
                } else {
                    eawf_hub::index::EntityKind::Task
                };
                index.moved_status(kind, key).map(str::to_owned)
            })
        };
        self.until(&format!("{key} is {status}"), || {
            Ok(now().as_deref() == Some(status))
        })
        .await
    }

    fn head(&self) -> Result<String, Box<dyn Error>> {
        git(&self.main, &["rev-parse", "HEAD"])
    }
}

/// A hub in `base` under the user layer `layer` that closes a repository nobody
/// asked for in `idle_drop`.
fn hub(base: &Path, layer: &str, idle_drop: Duration) -> Result<Arc<Hub>, Box<dyn Error>> {
    let instance = Instance::parse(&format!("loop-{}", std::process::id()))?;
    let identity = Identity::running(instance.clone(), base.join("hub"));
    let mut workers = Workers::host(&identity);
    workers.operator_home = base.join("operator");
    workers.env.clear();
    workers.env.insert("PATH".into(), "/usr/bin:/bin".into());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        let profile = std::path::absolute(profile)?;
        let name = "LLVM_PROFILE_FILE".into();
        workers.env.insert(name, profile.into_os_string());
    }
    workers.user_config = base.join("config.toml");
    workers.claude_token = base.join("token");
    workers.confinement = Confinement::Off;
    workers.claude_sdk = install(base, &base.join("worker"))?;
    fs::create_dir_all(&workers.operator_home)?;
    fs::write(&workers.user_config, layer)?;
    fs::write(&workers.claude_token, "made-up-token")?;
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance,
    };
    let settings = Settings {
        idle_drop,
        ..Settings::new(writer)
    };
    Ok(Arc::new(Hub::new(HubParts {
        workers,
        scheduler: Scheduler::new(|| Ok(u64::MAX)),
        ..HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(identity),
        )
    })))
}

/// Moves the clock of the hub past the next try.
async fn past_retry() {
    // What filed a notice may not be over yet, and the next try counts from
    // its end.
    tokio::time::sleep(QUIET).await;
    tokio::time::pause();
    tokio::time::advance(PAST_RETRY).await;
    tokio::time::resume();
}

/// Lets the time pass after which the loop tries a login again that no sign-in
/// changed.
async fn past_slow_retry() {
    for _ in 0..20 {
        tokio::time::pause();
        tokio::time::advance(PAST_RETRY).await;
        tokio::time::resume();
    }
}

fn pair(name: &str, about: &str) -> (String, String) {
    (name.to_owned(), about.to_owned())
}

#[tokio::test]
async fn batch_loop_runs_two_batches_with_a_dependency_to_completed() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1, 2], "met")?;
    fixture.says(2, &[3], "met")?;

    fixture
        .run(
            2,
            &[
                (1, 1, &[], "test -f src/abc-0001"),
                (2, 1, &[1], "test -f src/abc-0001 && test -f src/abc-0002"),
                (3, 2, &[], "test -f src/abc-0002 && test -f src/abc-0003"),
            ],
        )
        .await?;
    fixture.reaches("BAT-0002", "COMPLETED").await?;

    assert_eq!(
        fixture.steps()?,
        [
            pair("landed", "ABC-0001"),
            pair("landed", "ABC-0002"),
            pair("audited", "BAT-0001"),
            pair("landed", "ABC-0003"),
            pair("audited", "BAT-0002"),
        ]
    );
    // Three workers and two auditors, and no second try of any.
    assert_eq!(fixture.runs()?, 5);
    let moves: Vec<String> = fixture
        .records("entity.status")?
        .into_iter()
        .map(|(_, moved)| moved["entity"].to_string())
        .filter(|moved| moved.contains("BAT-"))
        .collect();
    assert_eq!(moves.len(), 4, "{moves:?}");
    for (moved, (batch, to)) in moves.iter().zip([
        ("BAT-0001", "ACTIVE"),
        ("BAT-0001", "COMPLETED"),
        ("BAT-0002", "ACTIVE"),
        ("BAT-0002", "COMPLETED"),
    ]) {
        let to = format!("\"to\":\"{to}\"");
        assert!(moved.contains(batch) && moved.contains(&to), "{moves:?}");
    }
    // Each Task started from what landed before it, so each pick is the
    // commit of its worker itself.
    let landings = fixture.landings()?;
    for pair in landings.windows(2) {
        assert_eq!(pair[1]["onto"], pair[0]["sha"], "{landings:?}");
    }
    assert_eq!(fixture.head()?, landings[2]["sha"]);
    assert_eq!(git(&fixture.main, &["rev-list", "--count", "HEAD"])?, "4");
    assert_eq!(git(&fixture.main, &["status", "--porcelain"])?, "");
    assert!(fixture.notices()?.is_empty(), "{:?}", fixture.notices()?);
    let status = fixture.status().await?;
    assert_eq!(status["active_milestone"], "MLS-0001");
    assert!(status["batch"].is_null(), "{status}");
    Ok(())
}

#[tokio::test]
async fn batch_loop_starts_no_run_while_the_session_is_the_driver() -> TestResult {
    let fixture = Fixture::new(&format!("{CLAUDE}{SESSION}")).await?;

    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.reaches("BAT-0001", "ACTIVE").await?;
    tokio::time::sleep(QUIET).await;
    past_retry().await;
    tokio::time::sleep(QUIET).await;

    assert_eq!(fixture.runs()?, 0);
    let status = fixture.status().await?;
    assert_eq!(
        status["batch"],
        json!({
            "key": "BAT-0001", "status": "ACTIVE",
            "tasks": [{"key": "ABC-0001", "status": "PLANNED"}],
            "waits_for": ["ABC-0001 waits for your session to dispatch it"],
        })
    );
    Ok(())
}

#[tokio::test]
async fn batch_loop_holds_a_batch_whose_audit_failed_with_one_question() -> TestResult {
    let fixture = Fixture::new(&format!("{CLAUDE}{ONCE}")).await?;
    fixture.says(1, &[1], "unmet")?;

    fixture
        .run(2, &[(1, 1, &[], "true"), (2, 2, &[], "true")])
        .await?;
    let (question, waits_for) = fixture.asked().await?;

    let text = question["explanation"]["body"].as_str().unwrap_or_default();
    assert!(text.contains("the Batch had 1 audit,"), "{text}");
    assert!(text.contains("ABC-0001 c1"), "{text}");
    let line = "BAT-0001 waits for your answer to ACT-0001; eawf question list shows it";
    assert_eq!(waits_for, json!([line]));
    assert_eq!(
        fixture.steps()?,
        [pair("landed", "ABC-0001"), pair("audited", "BAT-0001")]
    );
    assert_eq!(fixture.runs()?, 2);
    assert!(fixture.records("notice")?.is_empty());
    fixture.reaches("BAT-0001", "ACTIVE").await?;
    fixture.reaches("BAT-0002", "PLANNED").await
}

#[tokio::test]
async fn batch_loop_audits_again_later_when_no_auditor_could_start() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    let bundle = fixture.root.path().join("worker-claude");
    let away = fixture.root.path().join("away");
    fs::rename(&bundle, &away)?;
    fixture.release()?;

    let text = fixture.notice("audit_waits").await?;
    assert!(text.ends_with("the hub tries again by itself"), "{text}");
    // Each try makes its worktree and removes it again.
    let worktrees = || fs::metadata(fixture.main.join(".git/worktrees"))?.modified();
    tokio::time::sleep(QUIET).await;
    let tried = worktrees()?;
    tokio::time::sleep(QUIET).await;
    assert_eq!(worktrees()?, tried, "it does not wait for the next try");
    past_retry().await;
    fixture
        .until("the next try", || Ok(worktrees()? != tried))
        .await?;

    fs::rename(&away, &bundle)?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture
        .until("the notice is cleared", || {
            Ok(fixture.notices()?.is_empty())
        })
        .await?;
    assert_eq!(
        fixture.steps()?,
        [pair("landed", "ABC-0001"), pair("audited", "BAT-0001")]
    );
    Ok(())
}

/// Each try costs a Run and the gates of the whole Batch.
#[tokio::test]
async fn batch_loop_waits_longer_each_time_an_auditor_run_does_not_start() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    // The gates of the audit shut the folder in which the auditor is to get its
    // Run home, until the test opens it for the next try.
    let homes = fixture.root.path().join("hub/runs");
    let away = fixture.root.path().join("away");
    fs::create_dir(&away)?;
    let gate = format!(
        "case \"${{PWD##*/}}\" in audit-*) if [ -d '{away}' ]; then mv '{homes}'/* '{away}'; chmod 500 '{homes}'; fi;; esac",
        away = away.display(),
        homes = homes.display()
    );
    let open = || fs::set_permissions(&homes, fs::Permissions::from_mode(0o700));
    fixture.run(1, &[(1, 1, &[], &gate)]).await?;

    let text = fixture.notice("audit_waits").await?;
    for part in [
        "RUN-00000002 did not come to decide: run_home_unavailable: ",
        "the hub tries again by itself",
    ] {
        assert!(text.contains(part), "{text}");
    }
    open()?;
    // After 30 s, and then after a minute.
    for (runs, waits) in [(3, 1), (4, 2)] {
        for _ in 1..waits {
            past_retry().await;
            tokio::time::sleep(QUIET).await;
            assert_eq!(fixture.runs()?, runs - 1, "it waits no longer than before");
        }
        past_retry().await;
        fixture
            .until("the next try", || Ok(fixture.runs()? == runs))
            .await?;
        let says = format!("RUN-{runs:08} did not come");
        fixture
            .until("its notice", || {
                let notices = fixture.notices()?;
                Ok(notices.iter().any(|(_, text)| text.contains(&says)))
            })
            .await?;
        open()?;
    }

    fs::remove_dir_all(&away)?;
    for _ in 0..4 {
        past_retry().await;
    }
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture
        .until("the notice is cleared", || {
            Ok(fixture.notices()?.is_empty())
        })
        .await
}

#[tokio::test]
async fn batch_loop_starts_no_further_auditor_after_two_without_a_verdict() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;

    // An auditor with no summary to give crashes.
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let (question, waits_for) = fixture.asked().await?;

    let text = question["question"].as_str().unwrap_or_default();
    assert!(
        text.contains("the audit of BAT-0001 has no verdict"),
        "{text}"
    );
    assert_eq!(fixture.runs()?, 3);
    assert_eq!(fixture.steps()?, [pair("landed", "ABC-0001")]);
    let line = "BAT-0001 waits for your answer to ACT-0001; eawf question list shows it";
    assert_eq!(waits_for, json!([line]));
    Ok(())
}

#[tokio::test]
async fn batch_loop_lands_no_conflict_twice_and_keeps_the_checkout() -> TestResult {
    let fixture = Fixture::new(&format!("{CLAUDE}{ONCE}")).await?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    fs::write(fixture.main.join("src/abc-0001"), "the owner's\n")?;
    git(&fixture.main, &["add", "--all"])?;
    git(&fixture.main, &["commit", "--quiet", "-m", "the owner's"])?;
    let own = fixture.head()?;
    fixture.release()?;

    let (question, waits_for) = fixture.asked().await?;

    let text = question["explanation"]["body"].as_str().unwrap_or_default();
    assert!(text.contains("RUN-00000001: land_conflict: "), "{text}");
    assert!(
        text.ends_with("conflicts with the branch in src/abc-0001"),
        "{text}"
    );
    let line =
        "ABC-0001 is FAILED and waits for your answer to ACT-0001; eawf question list shows it";
    assert_eq!(waits_for, json!([line]));
    assert_eq!(fixture.records("run.error")?.len(), 1);
    assert!(fixture.records("notice")?.is_empty());
    assert_eq!(fixture.head()?, own);
    assert_eq!(git(&fixture.main, &["status", "--porcelain"])?, "");
    assert!(fixture.steps()?.is_empty());
    fixture.reaches("ABC-0001", "FAILED").await
}

#[tokio::test]
async fn landing_waits_for_an_uncommitted_change_and_keeps_the_owners_commit() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    fs::write(fixture.main.join("src/a"), "the owner's\n")?;
    let before = fixture.head()?;
    fixture.release()?;

    let text = fixture.notice("landing_waits").await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;

    assert!(text.starts_with("land_checkout_dirty: ABC-0001"), "{text}");
    assert!(text.contains("src/a"), "{text}");
    assert_eq!(fixture.records("notice")?.len(), 1);
    fixture.reaches("ABC-0001", "READY_TO_INTEGRATE").await?;
    assert_eq!(fixture.head()?, before);
    let changed = fs::read_to_string(fixture.main.join("src/a"))?;
    assert_eq!(changed, "the owner's\n");
    let status = fixture.status().await?;
    assert_eq!(status["batch"]["waits_for"], json!([text]));

    git(
        &fixture.main,
        &["commit", "--quiet", "--all", "-m", "the owner's"],
    )?;
    let own = fixture.head()?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    let landings = fixture.landings()?;
    assert_eq!(landings.len(), 1);
    assert_eq!(landings[0]["onto"], own.as_str());
    assert_eq!(git(&fixture.main, &["rev-parse", "HEAD~1"])?, own);
    fixture
        .until("the notice is cleared", || {
            Ok(fixture.notices()?.is_empty())
        })
        .await
}

#[tokio::test]
async fn landing_waits_while_another_branch_is_checked_out() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    git(&fixture.main, &["switch", "--quiet", "--create", "other"])?;
    let before = fixture.head()?;
    fixture.release()?;

    let text = fixture.notice("landing_waits").await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;

    assert!(text.starts_with("land_branch_mismatch: ABC-0001"), "{text}");
    assert!(text.ends_with("check out feature/abc there"), "{text}");
    assert_eq!(fixture.records("notice")?.len(), 1);
    fixture.reaches("ABC-0001", "READY_TO_INTEGRATE").await?;
    for branch in ["other", "feature/abc"] {
        assert_eq!(git(&fixture.main, &["rev-parse", branch])?, before);
    }

    git(&fixture.main, &["switch", "--quiet", "feature/abc"])?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    assert_eq!(fixture.landings()?.len(), 1);
    assert_eq!(git(&fixture.main, &["rev-parse", "other"])?, before);
    fixture
        .until("the notice is cleared", || {
            Ok(fixture.notices()?.is_empty())
        })
        .await
}

#[tokio::test]
async fn landing_waits_when_the_branch_left_the_start_of_the_task() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    let start = fixture.head()?;
    git(
        &fixture.main,
        &["commit", "--quiet", "--amend", "-m", "written anew"],
    )?;
    let own = fixture.head()?;
    fixture.release()?;

    let text = fixture.notice("landing_waits").await?;

    let why = format!("it started at {start}, which is not on feature/abc");
    assert!(text.contains(&why), "{text}");
    assert_eq!(fixture.head()?, own);
    fixture.reaches("ABC-0001", "READY_TO_INTEGRATE").await
}

#[tokio::test]
async fn batch_loop_dispatches_no_task_from_another_branch() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    git(&fixture.main, &["switch", "--quiet", "--create", "other"])?;

    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let text = fixture.notice("dispatch_waits").await?;
    tokio::time::sleep(QUIET).await;

    assert!(text.ends_with("check out feature/abc"), "{text}");
    assert_eq!(fixture.runs()?, 0);
    git(&fixture.main, &["switch", "--quiet", "feature/abc"])?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture
        .until("the notice is cleared", || {
            Ok(fixture.notices()?.is_empty())
        })
        .await
}

#[tokio::test]
async fn batch_loop_says_why_no_provider_takes_a_task() -> TestResult {
    let fixture = Fixture::new("schema_version = \"2.0\"\n").await?;

    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let text = fixture.notice("dispatch_waits").await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;

    assert!(text.starts_with("ABC-0001 waits for a worker: "), "{text}");
    assert_eq!(fixture.runs()?, 0);
    let notices = fixture.records("notice")?.into_iter();
    let mine = notices.filter(|(_, notice)| notice["code"] == "dispatch_waits");
    assert_eq!(mine.count(), 1);
    Ok(())
}

#[tokio::test]
async fn batch_loop_leaves_a_cancelled_task_until_the_operator_dispatches_it() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    let idle = fixture.folder().join("idle");
    fs::write(&idle, "")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.reaches("ABC-0001", "RUNNING").await?;
    let cancel = json!({
        "run": "RUN-00000001", "control": "cancel", "idempotency_key": "cancel",
    });
    fixture.call("runtime.run.control.request", cancel).await?;
    fixture.reaches("ABC-0001", "PLANNED").await?;
    fs::remove_file(idle)?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(fixture.runs()?, 1);

    let dispatch = json!({"task": "ABC-0001", "idempotency_key": "again"});
    fixture.call("runtime.task.dispatch", dispatch).await?;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    // The second worker and the auditor.
    assert_eq!(fixture.runs()?, 3);
    Ok(())
}

/// Lets an hour pass for the loop, which wakes each 30 s meanwhile.
async fn an_hour() {
    for _ in 0..120 {
        tokio::time::pause();
        tokio::time::advance(PAST_RETRY).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// An auditor whose login is refused as `scene` has it is not started again on
/// that login, as each start costs a Run and the gates of the Batch, and is
/// once the operator signed in, with no restart of the hub.
async fn held_by_its_login(scene: &str) -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.scene(scene)?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;

    let text = fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;
    let (runs, written) = (fixture.runs()?, fixture.written()?);
    an_hour().await;

    assert!(text.contains("eawf setup --claude-token"), "{text}");
    assert!(!text.contains("restart"), "{text}");
    assert_eq!(fixture.runs()?, runs);
    assert_eq!(fixture.written()?, written);
    let status = fixture.status().await?;
    assert_eq!(status["batch"]["waits_for"], json!([text]));

    fs::remove_file(fixture.folder().join("scene"))?;
    fs::write(fixture.root.path().join("token"), "another-made-up-token")?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    assert_eq!(fixture.runs()?, runs + 1);
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_audits_by_itself_once_the_operator_signed_in() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    let token = fixture.root.path().join("token");
    fs::remove_file(&token)?;
    fixture.release()?;

    let text = fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;
    let written = fixture.written()?;
    an_hour().await;
    // No Run, no result of a gate and no notice.
    assert_eq!(fixture.written()?, written);
    assert_eq!(fixture.runs()?, 1);
    assert!(!text.contains("restart"), "{text}");

    fs::write(token, "made-up-token")?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    assert_eq!(fixture.runs()?, 2);
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_starts_no_auditor_again_on_a_login_the_provider_refused() -> TestResult {
    held_by_its_login("auth_failure").await
}

#[tokio::test]
async fn batch_loop_starts_no_auditor_again_on_another_login() -> TestResult {
    held_by_its_login("wrong_auth").await
}

#[tokio::test]
async fn batch_loop_starts_no_auditor_again_without_a_login() -> TestResult {
    held_by_its_login("no_login").await
}

#[tokio::test]
async fn batch_loop_names_only_the_login_once_the_audit_waits_for_one() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    let in_the_way = fixture.repo.worktree("audit-bat-0001");
    fs::create_dir_all(in_the_way.parent().ok_or("no parent")?)?;
    fs::write(&in_the_way, "the owner's")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.notice("audit_waits").await?;

    fs::remove_file(fixture.root.path().join("token"))?;
    fs::remove_file(in_the_way)?;
    past_retry().await;
    let text = fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;

    let status = fixture.status().await?;
    assert_eq!(status["batch"]["waits_for"], json!([text]));
    Ok(())
}

/// Each such audit costs several Runs, and nobody has to sign in.
#[tokio::test]
async fn batch_loop_audits_again_slowly_after_each_auditor_was_limited() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    let limited = fixture.folder().join("limited");
    fs::write(&limited, "")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let text = fixture.notice("rate_limited").await?;
    assert!(text.ends_with("starts again by itself"), "{text}");
    let runs = fixture.runs()?;
    fs::remove_file(limited)?;
    for _ in 0..3 {
        past_retry().await;
    }
    tokio::time::sleep(QUIET).await;
    assert_eq!(fixture.runs()?, runs);

    past_slow_retry().await;

    fixture.reaches("BAT-0001", "COMPLETED").await?;
    assert_eq!(fixture.runs()?, runs + 1);
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_holds_no_old_refusal_against_a_login_that_was_renewed() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.scene("no_login")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;
    let limited = fixture.folder().join("limited");
    fs::write(&limited, "")?;
    fs::remove_file(fixture.folder().join("scene"))?;
    fs::write(fixture.root.path().join("token"), "another-made-up-token")?;
    past_retry().await;
    fixture.notice("rate_limited").await?;
    tokio::time::sleep(QUIET).await;

    fs::remove_file(limited)?;
    past_slow_retry().await;

    fixture.reaches("BAT-0001", "COMPLETED").await
}

/// The provider refuses the login once; the worker of an added Task then works
/// on it.
#[tokio::test]
async fn batch_loop_audits_again_once_a_later_run_completed_on_the_refused_login() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1, 2], "met")?;
    fixture.scene("no_login")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;
    fs::remove_file(fixture.folder().join("scene"))?;
    let runs = fixture.runs()?;

    let more = fixture.plan(2, &[], &[(2, 1, &[], "true")])?;
    fixture.apply(more).await?;

    fixture.reaches("BAT-0001", "COMPLETED").await?;
    // The worker and the auditor.
    assert_eq!(fixture.runs()?, runs + 2);
    fixture.cleared().await
}

/// The token is saved after the audit began, so it is none that was refused.
#[tokio::test]
async fn batch_loop_audits_again_for_a_sign_in_during_the_refused_audit() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.scene("no_login")?;
    let hang = fixture.hang()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let started = fixture.folder().join("started-audit-bat-0001");
    fixture
        .until("the auditor is at work", || Ok(started.exists()))
        .await?;
    fs::write(fixture.root.path().join("token"), "another-made-up-token")?;
    let scene = fixture.folder().join("scene");
    let runs = fixture.runs()?;
    fs::remove_file(hang)?;
    fixture.notice("login_missing").await?;
    fs::remove_file(scene)?;

    past_retry().await;

    fixture.reaches("BAT-0001", "COMPLETED").await?;
    assert_eq!(fixture.runs()?, runs + 1);
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_names_no_login_while_the_session_is_the_driver() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.scene("no_login")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let text = fixture.notice("login_missing").await?;
    let runs = fixture.runs()?;
    let config = fixture.root.path().join("config.toml");

    fs::write(&config, format!("{CLAUDE}{SESSION}"))?;
    past_retry().await;
    fixture.cleared().await?;

    // The same login is still refused, and the notice says so again.
    fs::write(&config, CLAUDE)?;
    past_retry().await;
    assert_eq!(fixture.notice("login_missing").await?, text);
    tokio::time::sleep(QUIET).await;
    assert_eq!(fixture.runs()?, runs);
    Ok(())
}

/// The worker of the added Task completes on the login, so the audit tries it
/// again, which the provider refuses once more.
#[tokio::test]
async fn batch_loop_tries_a_refused_login_once_after_a_later_run_completed_on_it() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1, 2], "met")?;
    fixture.scene("no_login")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    let text = fixture.notice("login_missing").await?;
    tokio::time::sleep(QUIET).await;
    let runs = fixture.runs()?;

    fixture.hold()?;
    let more = fixture.plan(2, &[], &[(2, 1, &[], "true")])?;
    fixture.apply(more).await?;
    fixture.cleared().await?;
    fixture.release()?;
    fixture.reaches("ABC-0002", "COMPLETED").await?;
    // The worker and one auditor.
    fixture
        .until("the next audit", || Ok(fixture.runs()? == runs + 2))
        .await?;
    assert_eq!(fixture.notice("login_missing").await?, text);
    tokio::time::sleep(QUIET).await;
    let written = fixture.written()?;
    an_hour().await;
    assert_eq!(fixture.written()?, written);
    assert_eq!(fixture.runs()?, runs + 2);

    fs::remove_file(fixture.folder().join("scene"))?;
    fs::write(fixture.root.path().join("token"), "another-made-up-token")?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_starts_no_auditor_again_that_was_cancelled() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    let text = fixture.held().await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;

    assert!(text.contains("after a restart"), "{text}");
    assert_eq!(fixture.runs()?, 2);
    Ok(())
}

#[tokio::test]
async fn batch_loop_audits_a_held_batch_again_once_new_work_landed() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1, 2], "met")?;
    fixture.held().await?;

    let mut more = fixture.plan(1, &[], &[(2, 1, &[], "true")])?;
    more["plan"] = json!("PRV-0002");
    fixture.apply(more).await?;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    fixture.cleared().await?;
    assert_eq!(
        fixture.steps()?,
        [
            pair("landed", "ABC-0001"),
            pair("landed", "ABC-0002"),
            pair("audited", "BAT-0001"),
        ]
    );
    Ok(())
}

/// A Batch whose one Task is to land, while the evidence of its gates cannot
/// be written: the gates of its audit then give no result. Returns the two
/// places of the evidence folder.
async fn without_evidence(fixture: &Fixture) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    fs::write(fixture.main.join("src/a"), "the owner's\n")?;
    fixture.release()?;
    fixture.notice("landing_waits").await?;
    let evidence = fixture.repo.local(LocalKind::Evidence)?;
    let away = fixture.root.path().join("evidence");
    fs::rename(&evidence, &away)?;
    fs::write(&evidence, "")?;
    fixture.commit("the owner's")?;
    past_retry().await;
    fixture.notice("gates_not_run").await?;
    Ok((evidence, away))
}

#[tokio::test]
async fn batch_loop_clears_the_notice_of_gates_once_they_ran() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    let (evidence, away) = without_evidence(&fixture).await?;

    fs::remove_file(&evidence)?;
    fs::rename(away, evidence)?;
    past_retry().await;

    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture.cleared().await
}

#[tokio::test]
async fn batch_loop_waits_longer_each_time_the_gates_give_no_result() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    without_evidence(&fixture).await?;
    tokio::time::sleep(QUIET).await;
    let runs = fixture.runs()?;

    past_retry().await;
    fixture
        .until("the second try", || Ok(fixture.runs()? == runs + 1))
        .await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(fixture.runs()?, runs + 1);
    past_retry().await;

    fixture
        .until("the third try", || Ok(fixture.runs()? == runs + 2))
        .await
}

#[tokio::test]
async fn batch_loop_lands_the_next_task_after_one_that_is_refused() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.hold()?;
    // The second one is ready later, and is tried behind the first.
    fixture
        .run(1, &[(1, 1, &[], "true"), (2, 1, &[], "sleep 1")])
        .await?;
    fixture.started().await?;
    fs::write(fixture.main.join("src/abc-0001"), "the owner's\n")?;
    fixture.release()?;

    fixture.notice("landing_waits").await?;
    fixture.reaches("ABC-0002", "COMPLETED").await?;
    fixture.reaches("ABC-0001", "READY_TO_INTEGRATE").await?;
    assert_eq!(fixture.steps()?, [pair("landed", "ABC-0002")]);
    Ok(())
}

#[tokio::test]
async fn batch_loop_audits_the_branch_of_the_milestone_and_not_the_checkout() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    let bundle = fixture.root.path().join("worker-claude");
    let away = fixture.root.path().join("away");
    fs::rename(&bundle, &away)?;
    fixture.release()?;
    fixture.notice("audit_waits").await?;
    git(&fixture.main, &["switch", "--quiet", "--create", "other"])?;
    fs::write(fixture.main.join("src/a"), "the owner's\n")?;
    fixture.commit("the owner's")?;

    fs::rename(&away, &bundle)?;
    past_retry().await;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    let steps = fixture.records("batch.step")?;
    let audited = steps.iter().find(|(_, step)| step["step"] == "audited");
    let (_, audited) = audited.ok_or("no audit")?;
    let branch = git(&fixture.main, &["rev-parse", "feature/abc"])?;
    assert_eq!(audited["ref"]["commit"], branch.as_str());
    Ok(())
}

#[tokio::test]
async fn batch_loop_takes_up_a_plan_applied_while_it_has_nothing_to_do() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.says(2, &[2], "met")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    tokio::time::sleep(QUIET).await;

    let next = fixture.plan(2, &[2], &[(2, 2, &[], "true")])?;
    fixture.apply(next).await?;

    fixture.reaches("BAT-0002", "COMPLETED").await
}

#[tokio::test]
async fn landing_waits_no_longer_once_a_question_was_answered() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    fs::write(fixture.main.join("src/a"), "the owner's\n")?;
    fixture.release()?;
    fixture.notice("landing_waits").await?;
    tokio::time::sleep(QUIET).await;
    fixture.commit("the owner's")?;
    let since = std::time::Instant::now();

    let asked = include_str!("../../eawf-store/tests/fixtures/run-records/question.set.jsonl");
    let first = asked.lines().next().ok_or("no record")?;
    let mut asked: Value = serde_json::from_str(first)?;
    let asked = serde_json::from_value(asked["data"].take())?;
    fixture.write(Body::QuestionSet(asked)).await?;
    fixture.reaches("ABC-0001", "COMPLETED").await?;

    // The clock was not moved, so this was not the try every 30 s.
    assert!(since.elapsed() < Duration::from_secs(25));
    Ok(())
}

#[tokio::test]
async fn landing_waits_for_the_audit_of_another_milestone_and_says_so() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture.says(2, &[2], "met")?;
    let hang = fixture.hang()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture
        .until("the auditor runs", || Ok(fixture.runs()? == 2))
        .await?;
    let next = fixture.plan(2, &[2], &[(2, 2, &[], "true")])?;
    fixture.apply(next).await?;
    fixture.reaches("ABC-0002", "READY_TO_INTEGRATE").await?;
    tokio::time::sleep(QUIET).await;
    assert!(fixture.notices()?.is_empty(), "{:?}", fixture.notices()?);

    past_retry().await;
    let text = fixture.notice("landing_waits").await?;
    past_retry().await;
    tokio::time::sleep(QUIET).await;
    assert!(
        text.starts_with("ABC-0002 lands once the audit of BAT-0001 is over"),
        "{text}"
    );
    assert_eq!(fixture.records("notice")?.len(), 1);

    fs::remove_file(hang)?;
    fixture.reaches("BAT-0001", "COMPLETED").await?;
    fixture.reaches("BAT-0002", "COMPLETED").await?;
    fixture.cleared().await
}

#[tokio::test]
async fn landing_waits_with_the_name_of_a_branch_that_hides_characters() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.hold()?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.started().await?;
    let name = "x\u{202e}evil\u{200b}y";
    git(&fixture.main, &["switch", "--quiet", "--create", name])?;
    fixture.release()?;

    let text = fixture.notice("landing_waits").await?;

    assert!(text.contains("x\\u{202e}evil\\u{200b}y"), "{text}");
    Ok(())
}

#[tokio::test]
async fn batch_loop_audits_a_held_batch_again_after_it_fell_behind() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    // No timer ends this wait, only a loop that looks at everything anew.
    fixture.held().await?;

    let notice = json!({
        "key": "k", "code": "k", "text": "t", "subject": null, "cleared": true,
    });
    let mut last = None;
    for _ in 0..=SUBSCRIBER_QUEUE {
        let (actor, body) = (
            "hub".to_owned(),
            Body::Notice(serde_json::from_value(notice.clone())?),
        );
        last = Some(fixture.state.submit(NewRecord { actor, body })?);
    }
    // A record is on the bus before its answer comes. Nothing here gives the
    // thread to the loop, which would read the first ones and keep up; a future
    // that counts its polls would stop to answer until it does.
    let mut last = std::pin::pin!(tokio::task::unconstrained(last.ok_or("no record")?));
    let mut context = Context::from_waker(Waker::noop());
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Poll::Ready(written) = last.as_mut().poll(&mut context) {
            written?;
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }

    fixture.reaches("BAT-0001", "COMPLETED").await
}

#[tokio::test]
async fn batch_loop_keeps_the_repository_of_a_batch_at_work_open() -> TestResult {
    // The hub measures this time by another clock than the loop its own, so a
    // short one stands for the half hour.
    let fixture = Fixture::with(CLAUDE, Duration::from_secs(2)).await?;
    fixture.held().await?;
    let Fixture {
        root: _root,
        repo,
        hub,
        state,
        ..
    } = fixture;
    drop(state);

    for _ in 0..16 {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11 * 60)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    assert_eq!(hub.repos.loaded().len(), 1);
    // To open it anew would try the audit once more.
    let mut notices = 0;
    for file in fs::read_dir(repo.runtime_path(RuntimeKind::Log))? {
        let text = fs::read_to_string(file?.path())?;
        notices += text.matches("\"code\":\"audit_held\"").count();
    }
    assert_eq!(notices, 1);
    Ok(())
}

#[tokio::test]
async fn batch_loop_says_that_the_settings_cannot_be_read() -> TestResult {
    let fixture = Fixture::new("[[[").await?;

    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.notice("dispatch_waits").await?;

    assert_eq!(fixture.runs()?, 0);
    Ok(())
}

#[tokio::test]
async fn batch_loop_tells_nothing_of_a_task_that_waits_for_the_files_of_another() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1, 2], "met")?;
    let mut plan = fixture.plan(1, &[1], &[(1, 1, &[], "true"), (2, 1, &[], "true")])?;
    for task in [0, 1] {
        plan["tasks"][task]["write_claims"] = json!(["src/abc-0001", "src/abc-0002"]);
    }
    fixture.apply(plan).await?;
    at_boot(&fixture.hub).await;

    fixture.reaches("BAT-0001", "COMPLETED").await?;

    assert_eq!(fixture.records("notice")?, []);
    Ok(())
}

#[tokio::test]
async fn batch_loop_lets_others_pass_an_exclusive_task_it_cannot_dispatch() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    let mut plan = fixture.plan(1, &[1], &[(1, 1, &[], "true"), (2, 1, &[], "true")])?;
    plan["tasks"][0]["exclusive"] = json!(true);
    // No worker takes a message this long.
    plan["tasks"][0]["criteria"][0]["text"] = json!("x".repeat(70_000));
    fixture.apply(plan).await?;
    at_boot(&fixture.hub).await;

    fixture.reaches("ABC-0002", "COMPLETED").await?;

    let (question, waits_for) = fixture.asked().await?;
    assert!(
        question["subject_ref"]
            .as_str()
            .is_some_and(|task| task.ends_with("/ABC-0001"))
    );
    let line =
        "ABC-0001 cannot start and waits for your answer to ACT-0001; eawf question list shows it";
    assert_eq!(waits_for, json!([line]));
    assert_eq!(fixture.records("notice")?, []);
    fixture.reaches("ABC-0001", "PLANNED").await
}

#[tokio::test]
async fn batch_loop_files_one_notice_for_an_exclusive_task_while_another_runs() -> TestResult {
    // No login takes a Task of this size.
    let route = "[routing]\nfallback = { on = [], to = [] }\n[routing.routes]\n\"implement@XL\" = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n";
    let fixture = Fixture::new(&format!("{CLAUDE}{route}")).await?;
    fixture.hold()?;
    let mut plan = fixture.plan(1, &[1], &[(1, 1, &[], "true"), (2, 1, &[], "true")])?;
    plan["tasks"][0]["exclusive"] = json!(true);
    plan["tasks"][0]["effort_bucket"] = json!("XL");
    fixture.apply(plan).await?;
    at_boot(&fixture.hub).await;
    let text = fixture.notice("dispatch_waits").await?;
    fixture.reaches("ABC-0002", "RUNNING").await?;

    for _ in 0..3 {
        past_retry().await;
    }
    // The loop looks at the Task again for a plan that is none of its own.
    fixture.apply(fixture.plan(2, &[2], &[])?).await?;
    fixture.reaches("BAT-0002", "COMPLETED").await?;
    tokio::time::sleep(QUIET).await;

    assert_eq!(fixture.records("notice")?.len(), 1);
    assert_eq!(
        fixture.notices()?,
        [pair("dispatch_waits", &text)],
        "its notice stands"
    );
    fixture.release()
}

#[tokio::test]
async fn batch_loop_starts_a_new_run_for_a_failed_task_put_back() -> TestResult {
    let fixture = Fixture::new(&format!("{CLAUDE}{ONCE}")).await?;
    fixture.says(1, &[1], "met")?;
    let crash = fixture.folder().join("crash");
    fs::write(&crash, "")?;
    fixture.run(1, &[(1, 1, &[], "true")]).await?;
    fixture.reaches("ABC-0001", "FAILED").await?;
    let runs = fixture.runs()?;

    fs::remove_file(crash)?;
    let back = json!({"task": "ABC-0001", "status": "PLANNED"});
    fixture
        .write(Body::TaskStatus(serde_json::from_value(back)?))
        .await?;
    fixture.reaches("BAT-0001", "COMPLETED").await?;

    // One more worker and the auditor.
    assert_eq!(fixture.runs()?, runs + 2);
    Ok(())
}

#[tokio::test]
async fn batch_loop_starts_with_the_first_run_of_a_repository_opened_later() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    let mut plan = fixture.plan(1, &[1], &[(1, 1, &[], "true")])?;
    plan["batches"][0]["status"] = json!("ACTIVE");
    fixture.apply(plan).await?;
    let (root, main, repo, hub) = fixture.restarted().await?;
    at_boot(&hub).await;
    assert!(hub.repos.loaded().is_empty());
    let state = repo_for(&hub, &main)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    let fixture = Fixture {
        root,
        main,
        repo,
        hub,
        state,
    };
    fixture.state.load_runs().await?;
    tokio::time::sleep(QUIET).await;
    assert_eq!(fixture.runs()?, 0);

    let dispatch = json!({"task": "ABC-0001", "idempotency_key": "first"});
    fixture.call("runtime.task.dispatch", dispatch).await?;

    fixture.reaches("BAT-0001", "COMPLETED").await
}

#[tokio::test]
async fn batch_loop_opens_a_repository_again_once_it_can_be_read() -> TestResult {
    let fixture = Fixture::with(CLAUDE, Duration::from_secs(1)).await?;
    fixture.says(1, &[1], "met")?;
    // An opened repository gets another audit.
    fixture.held().await?;
    let Fixture {
        root,
        main,
        repo,
        hub,
        state,
    } = fixture;
    let mut files = Vec::new();
    for file in fs::read_dir(repo.runtime_path(RuntimeKind::Log))? {
        files.push(file?.path());
    }
    let mode = |mode| -> TestResult {
        for path in &files {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    };
    let is_open = async |wanted: bool| -> TestResult {
        let deadline = std::time::Instant::now() + WAIT;
        while hub.repos.loaded().is_empty() == wanted {
            if std::time::Instant::now() > deadline {
                return Err(format!("the repository is open: {}", !wanted).into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    };
    mode(0o000)?;
    drop(state);
    is_open(false).await?;
    tokio::time::sleep(QUIET).await;
    mode(0o644)?;
    tokio::time::sleep(QUIET).await;
    assert!(hub.repos.loaded().is_empty(), "the loop does not pause");

    past_retry().await;
    is_open(true).await?;

    let state = repo_for(&hub, &main)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    state.load_runs().await?;
    let fixture = Fixture {
        root,
        main,
        repo,
        hub,
        state,
    };
    fixture.reaches("BAT-0001", "COMPLETED").await
}

#[tokio::test]
async fn batch_loop_goes_on_once_the_log_can_be_read_again() -> TestResult {
    let fixture = Fixture::new(CLAUDE).await?;
    fixture.says(1, &[1], "met")?;
    fixture
        .apply(fixture.plan(1, &[1], &[(1, 1, &[], "true")])?)
        .await?;
    let notice = json!({
        "key": "k", "code": "k", "text": "t", "subject": null, "cleared": true,
    });
    fixture
        .write(Body::Notice(serde_json::from_value(notice)?))
        .await?;
    let (root, main, repo, hub) = fixture.restarted().await?;
    let state = repo_for(&hub, &main)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    let mut segments = Vec::new();
    for file in fs::read_dir(repo.runtime_path(RuntimeKind::Log))? {
        let path = file?.path();
        let name = path.file_name().map(|name| name.to_string_lossy());
        if name.is_some_and(|name| name.starts_with("run")) {
            segments.push(path);
        }
    }
    assert!(!segments.is_empty());
    let mode = |mode| -> TestResult {
        for path in &segments {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    };
    mode(0o000)?;
    at_boot(&hub).await;
    tokio::time::sleep(QUIET).await;
    mode(0o644)?;
    past_retry().await;

    let fixture = Fixture {
        root,
        main,
        repo,
        hub,
        state,
    };
    fixture.reaches("BAT-0001", "ACTIVE").await?;
    fixture.state.load_runs().await?;
    fixture.reaches("BAT-0001", "COMPLETED").await
}
