//! A hub with scripted workers that a test stops and starts again over the
//! repository of one Batch.
//!
//! Each hub runs on a runtime of its own, and a stop ends that runtime, so its
//! tasks end wherever they are, as with a hub that is killed. A worker, a
//! pre-commit hook or a gate waits while the file that names it is there, so a
//! test stops the hub at the step it means to. What a hub did and did not get
//! to record is made with [`Fixture::lose`], which cuts the log.

use std::error::Error;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::index::EntityKind;
use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::scheduler::queue::Scheduler;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::claude_sdk::Install;
use eawf_hub::worker::supervise::Workers;
use eawf_jail::Confinement;
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, Repo, RuntimeFile, RuntimeKind};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::runtime::Runtime;

pub type TestResult = Result<(), Box<dyn Error>>;

/// The Agent SDK version the made-up install has.
const SDK: &str = "0.3.354";

/// A user layer that sets the Claude login and who answers.
pub const CLAUDE: &str = "schema_version = \"2.0\"\n[operator]\nprincipal = \"OP-0007\"\n[accounts.claude]\nauth = \"subscription\"\n";

/// How long a step may take before its test fails: less than a test may, so
/// that it says what it waited for.
const WAIT: Duration = Duration::from_secs(15);

pub fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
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

/// The key of the Task `number`.
pub fn task(number: u32) -> String {
    format!("ABC-{number:04}")
}

/// Shell text that says `<what>-<name>` is at work in `folder` and waits while
/// the file `hold-<what>-<name>` is there, `<name>` the folder it runs in. It
/// ends with the hub `hub` that started it.
fn waits(folder: &Path, what: &str, hub: u32) -> String {
    let folder = folder.display();
    format!(
        "name=$(basename \"$PWD\")\n\
         : > '{folder}/at-{what}-'\"$name\"\n\
         while [ -e '{folder}/hold-{what}-'\"$name\" ]; do\n\
         [ -e '{folder}/dead-{hub}' ] && exit 1\n\
         sleep 0.02\n\
         done\n"
    )
}

/// An install of the Agent SDK worker in `base` for the hub number `hub`
/// whose worker is a shell script. It notes that it started, saves what it is
/// told and waits where a test holds it; then it writes the file of its Task
/// and reports it, or does what the script of [`Fixture::script`] says. While
/// the Task has a file `idle` it names its session and
/// does no more. In an audit worktree it plays the auditor.
fn install(base: &Path, folder: &Path, hub: u32) -> Result<Install, Box<dyn Error>> {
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
            "{waits}\
             case \"$name\" in audit-*) exec '{worker}' audit '{folder}';; esac\n\
             IFS= read -r told\n\
             printf '%s\\n' \"$told\" >> '{folder}/told-'\"$name\"\n\
             if [ -e '{folder}/idle-'\"$name\" ]; then exec '{worker}' sleep; fi\n\
             worker='{worker}'\n\
             script='{folder}/script-'\"$name\"-$(($(wc -l < '{folder}/told-'\"$name\")))\n\
             if [ -e \"$script\" ]; then . \"$script\"; fi\n\
             echo \"$name\" > src/\"$name\"\n\
             exec '{worker}' work src/\"$name\"\n",
            waits = waits(folder, "worker", hub),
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

/// A process of a Run that outlived its hub, killed however the test ends.
pub struct Survivor {
    child: std::process::Child,
    /// The folder of the Run homes, which nobody may change.
    homes: PathBuf,
}

impl Drop for Survivor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::set_permissions(&self.homes, fs::Permissions::from_mode(0o700));
    }
}

/// The name the hubs of this test go by.
fn instance() -> Result<Instance, Box<dyn Error>> {
    Ok(Instance::parse(&format!("again-{}", std::process::id()))?)
}

/// A hub that runs.
struct Running {
    runtime: Runtime,
    hub: Arc<Hub>,
    state: Arc<RepoState>,
}

/// A repository on the branch `feature/abc` and the hub that runs its Batch,
/// while there is one.
pub struct Fixture {
    _root: TempDir,
    base: PathBuf,
    pub main: PathBuf,
    repo: Repo,
    layer: String,
    /// How many hubs ran.
    hubs: u32,
    running: Option<Running>,
}

impl Fixture {
    /// A repository whose plan has `tasks` Tasks in one Batch, and a hub that
    /// runs them under the user layer `layer`. What is to wait is held before
    /// by `hold`, each as in [`Self::hold`]. The gate of a Task notes the
    /// commit it runs on and passes when the Task's file is there and does not
    /// say that it is broken, unless [`Self::red`] has it fail. With the file
    /// `easy` in [`Self::folder`] it passes without the Task's file, too.
    pub fn new(layer: &str, tasks: u32, hold: &[&str]) -> Result<Self, Box<dyn Error>> {
        Self::planned(layer, &[tasks], hold)
    }

    /// [`Self::new`] with a Batch for each of `batches`, which has so many
    /// Tasks.
    pub fn planned(layer: &str, batches: &[u32], hold: &[&str]) -> Result<Self, Box<dyn Error>> {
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
        let mut fixture = Self {
            _root: root,
            base,
            main,
            repo,
            layer: layer.to_owned(),
            hubs: 0,
            running: None,
        };
        for held in hold {
            fixture.hold(held)?;
        }
        fixture.start()?;
        fixture.write(Body::PlanApplied(serde_json::from_value(
            fixture.plan(1, 1, batches)?,
        )?))?;
        fixture.boot()?;
        Ok(fixture)
    }

    /// The plan `plan` of the Milestone, with a new Batch for each of
    /// `batches`, which has so many Tasks; the first new keys of both have the
    /// number `first`.
    pub fn plan(&self, plan: u32, first: u32, batches: &[u32]) -> Result<Value, Box<dyn Error>> {
        let of_batch = (first..)
            .zip(batches)
            .flat_map(|(batch, tasks)| (0..*tasks).map(move |_| batch));
        let rows: Vec<Value> = (first..)
            .zip(batches)
            .map(|(batch, _)| {
                json!({
                    "key": format!("BAT-{batch:04}"), "milestone": "MLS-0001",
                    "status": "PLANNED", "title": "b",
                })
            })
            .collect();
        let tasks: Vec<Value> = (first..)
            .zip(of_batch)
            .map(|(number, batch)| {
                let file = format!("src/{}", task(number).to_lowercase());
                let folder = self.folder();
                let folder = folder.display();
                // A gate of an audit that a test spoils changes a file of the
                // worktree and waits there.
                let gate = format!(
                    "{waits}\
                     if [ -e '{folder}/hold-spoilt-'\"$name\" ]; then echo spoilt > src/a; fi\n\
                     git rev-parse HEAD >> '{folder}/gated-'\"$name\"\n\
                     {spoils}\
                     if [ -e '{folder}/red-'\"$name\" ]; then echo \"red in $name\"; exit 1; fi\n\
                     if grep -s broken {file}; then exit 1; fi\n\
                     test -f {file} || test -e '{folder}/easy'",
                    waits = waits(&self.folder(), "gate", 0),
                    spoils = waits(&self.folder(), "spoilt", 0),
                );
                json!({
                    "key": task(number), "title": "t", "kind": "feature", "origin": null,
                    "intent": "i", "depends_on": [], "status": "PLANNED",
                    "criteria": [{"id": "c1", "text": "the gate passes", "gate_ids": ["G-01"]}],
                    "write_claims": [file], "batch": format!("BAT-{batch:04}"),
                    "gates": [{"id": "G-01", "argv": ["sh", "-c", gate]}],
                })
            })
            .collect();
        Ok(json!({
            "plan": format!("PRV-{plan:04}"),
            "milestone": {
                "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                "status": "ACTIVE", "branch": "feature/abc",
                "base": git(&self.main, &["rev-parse", "HEAD"])?,
            },
            "batches": rows, "tasks": tasks, "cancelled": [],
        }))
    }

    pub fn folder(&self) -> PathBuf {
        self.base.join("worker")
    }

    fn running(&self) -> Result<&Running, Box<dyn Error>> {
        self.running.as_ref().ok_or_else(|| "no hub runs".into())
    }

    /// Opens the repository in a new hub, once the one before let go of it.
    fn start(&mut self) -> TestResult {
        self.hubs += 1;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let deadline = Instant::now() + WAIT;
        let (hub, state) = loop {
            let hub = {
                let _within = runtime.enter();
                self.hub()?
            };
            match runtime.block_on(repo_for(&hub, &self.main)) {
                Ok(state) => break (hub, state),
                Err(refusal) if Instant::now() > deadline => {
                    return Err(format!("{refusal:?}").into());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        self.running = Some(Running {
            runtime,
            hub,
            state,
        });
        Ok(())
    }

    /// Does what a hub does before it serves requests, then has it run the
    /// Batch.
    fn boot(&self) -> TestResult {
        let Running { runtime, hub, .. } = self.running()?;
        runtime.block_on(async {
            tokio::time::timeout(WAIT, eawf_hub::recovery::at_boot(hub)).await?;
            eawf_hub::scheduler::batch::at_boot(hub).await;
            Ok(())
        })
    }

    /// Stops the hub where it is, and waits until it let go of the log: its
    /// writer is a thread of its own, which still writes what is queued.
    pub fn stop(&mut self) -> TestResult {
        let Running {
            runtime,
            hub,
            state,
        } = self.running.take().ok_or("no hub runs")?;
        runtime.shutdown_timeout(WAIT);
        drop((state, hub));
        fs::write(self.folder().join(format!("dead-{}", self.hubs)), "")?;
        let lock = fs::File::open(self.repo.runtime_file(RuntimeFile::WriterLock)?)?;
        let deadline = Instant::now() + WAIT;
        while let Err(held) = lock.try_lock() {
            if Instant::now() > deadline {
                return Err(format!("the stopped hub holds the log: {held}").into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Starts the next hub over the repository.
    pub fn restart(&mut self) -> TestResult {
        self.start()?;
        self.boot()
    }

    /// Starts a process in a scope of the Run `run` that systemd refuses to
    /// stop, and makes a Run home that no hub can remove.
    pub fn survivor(&self, run: &str) -> Result<Survivor, Box<dyn Error>> {
        let homes = self.base.join("hub/runs");
        fs::create_dir_all(homes.join(format!("ABC-{run}")))?;
        fs::set_permissions(&homes, fs::Permissions::from_mode(0o500))?;
        let scope = eawf_jail::scope_unit(&instance()?, &"ABC".parse()?, &run.parse()?, 1);
        let child = std::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet"])
            .args(["--property=RefuseManualStop=yes", "--collect"])
            .arg(format!("--unit={scope}"))
            .args(["/bin/sh", "-c", "echo; exec sleep 300"])
            .stdout(Stdio::piped())
            .spawn();
        let mut survivor = Survivor {
            child: child?,
            homes,
        };
        let output = survivor.child.stdout.as_mut().ok_or("no output")?;
        output.read_exact(&mut [0])?;
        Ok(survivor)
    }

    fn hub(&self) -> Result<Arc<Hub>, Box<dyn Error>> {
        let base = &self.base;
        let hook = self.main.join(".git/hooks/pre-commit");
        if !hook.exists() {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o755)
                .open(hook)?
                .write_all(format!("#!/bin/sh\n{}", waits(&self.folder(), "hook", 0)).as_bytes())?;
        }
        let instance = instance()?;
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
        workers.claude_sdk = install(base, &self.folder(), self.hubs)?;
        fs::create_dir_all(&workers.operator_home)?;
        fs::write(&workers.user_config, &self.layer)?;
        fs::write(&workers.claude_token, "made-up-token")?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance,
        });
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

    /// Writes `body` and waits until it is synced.
    pub fn write(&self, body: Body) -> TestResult {
        let Running { runtime, state, .. } = self.running()?;
        let actor = "hub".to_owned();
        runtime.block_on(async {
            state.submit(NewRecord { actor, body })?.await?;
            // What the tests read of the index needs it.
            state.load_runs().await?;
            Ok(())
        })
    }

    /// Has the auditor that is told something as the `number`th call `c1` of
    /// each of `tasks` met, and `c2` of one named twice.
    pub fn says(&self, number: u32, tasks: &[u32]) -> TestResult {
        self.finds(number, tasks, json!([]))
    }

    /// [`Self::says`] with `findings`, as an auditor writes them.
    pub fn finds(&self, number: u32, tasks: &[u32], findings: Value) -> TestResult {
        let criteria: Vec<Value> = (1..)
            .zip(tasks)
            .map(|(at, number)| {
                let criterion = tasks[..at].iter().filter(|one| *one == number).count();
                json!({
                    "task": task(*number), "criterion": format!("c{criterion}"),
                    "outcome": "met", "evidence": "src:1",
                })
            })
            .collect();
        let summary = json!({"criteria": criteria, "findings": findings}).to_string();
        let file = self.folder().join(format!("summary-{number}"));
        Ok(fs::write(file, summary)?)
    }

    /// Has the worker that is told something as the `turn`th one of the Task
    /// `number` do `script`, shell text with the fake worker as `$worker`,
    /// before or in place of what it does by itself.
    pub fn script(&self, number: u32, turn: u32, script: &str) -> TestResult {
        let name = format!("script-{}-{turn}", task(number).to_lowercase());
        Ok(fs::write(self.folder().join(name), script)?)
    }

    /// Has the gates that run in the worktree `name` fail until
    /// [`Self::green`].
    pub fn red(&self, name: &str) -> TestResult {
        Ok(fs::write(self.folder().join(format!("red-{name}")), "")?)
    }

    pub fn green(&self, name: &str) -> TestResult {
        Ok(fs::remove_file(self.folder().join(format!("red-{name}")))?)
    }

    /// Each question the hub asked, as it stands now, in the order of its key.
    pub fn questions(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        self.running()?.state.read(|index| {
            let sets = index.question_sets().values();
            sets.flat_map(|opened| &opened.questions)
                .map(|question| Ok(serde_json::to_value(question)?))
                .collect()
        })
    }

    /// Waits until the `number`th question waits for its answer and returns
    /// it. No other one may wait.
    pub fn asked(&self, number: usize) -> Result<Value, Box<dyn Error>> {
        self.until(&format!("question {number}"), || {
            let all = self.questions()?;
            Ok(all.len() >= number && all[number - 1]["status"] == "WAITING")
        })?;
        let all = self.questions()?;
        let waiting = all.iter().filter(|one| one["status"] == "WAITING");
        assert_eq!((all.len(), waiting.count()), (number, 1), "{all:?}");
        Ok(all[number - 1].clone())
    }

    /// Answers `question` with its option `option` and the note `note`.
    pub fn pick(&self, question: &Value, option: &str, note: Option<&str>) -> TestResult {
        let key = question["key"].as_str().ok_or("no key")?;
        let note: serde_json::Map<String, Value> = note
            .map(|note| (key.to_owned(), json!(note)))
            .into_iter()
            .collect();
        let answer = json!({
            "key": key, "option_ids": {key: [option]}, "added_options": {}, "note": note,
            "all_recommended": false, "except": [], "channel": "cli", "expected_revision": 1,
            "idempotency_key": format!("answer-{key}"),
        });
        match self.call("question.answer", answer) {
            Ok(sealed) if sealed["resolutions"][0].is_object() => Ok(()),
            Ok(refusal) | Err(refusal) => Err(refusal.to_string().into()),
        }
    }

    /// The findings of the audits of the Batch, each as last recorded.
    pub fn findings(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut found: Vec<Value> = Vec::new();
        for one in self.records("finding.recorded")? {
            let id = one["finding"]["id"].clone();
            found.retain(|earlier| earlier["finding"]["id"] != id);
            found.push(one);
        }
        Ok(found)
    }

    /// The row of the Task `number` as it was created.
    pub fn row(&self, number: u32) -> Result<Value, Box<dyn Error>> {
        let rows = self.records("entity.created")?.into_iter();
        let mut rows = rows.map(|mut row| row["entity"]["row"].take());
        rows.find(|row| row["key"] == task(number).as_str())
            .ok_or_else(|| format!("no row of {}", task(number)).into())
    }

    /// The statuses the Task `number` was given, in order.
    pub fn moves(&self, number: u32) -> Result<Vec<String>, Box<dyn Error>> {
        let moves = self.records("task.status")?.into_iter();
        Ok(moves
            .filter(|moved| moved["task"] == task(number).as_str())
            .filter_map(|moved| moved["status"].as_str().map(str::to_owned))
            .collect())
    }

    /// Has `what` wait before it does anything: `worker-abc-0001`,
    /// `hook-abc-0001`, `gate-abc-0001` or the same of `audit-bat-0001`; and
    /// `idle-abc-0001` has the worker name its session before it waits.
    pub fn hold(&self, what: &str) -> TestResult {
        Ok(fs::write(self.held(what), "")?)
    }

    pub fn release(&self, what: &str) -> TestResult {
        Ok(fs::remove_file(self.held(what))?)
    }

    fn held(&self, what: &str) -> PathBuf {
        let name = if what.starts_with("idle-") {
            what.to_owned()
        } else {
            format!("hold-{what}")
        };
        self.folder().join(name)
    }

    /// Waits until `what`, as for [`Self::hold`], is at work once more since
    /// the last call.
    pub fn at(&self, what: &str) -> TestResult {
        let file = self.folder().join(format!("at-{what}"));
        self.until(what, || Ok(file.exists()))?;
        Ok(fs::remove_file(file)?)
    }

    /// Waits until `is_so`, which `what` names.
    pub fn until(
        &self,
        what: &str,
        is_so: impl Fn() -> Result<bool, Box<dyn Error>>,
    ) -> TestResult {
        let deadline = Instant::now() + WAIT;
        while !is_so()? {
            if Instant::now() > deadline {
                let found = json!({
                    "notices": self.notices()?,
                    "steps": self.records("batch.step")?,
                    "errors": self.records("run.error")?,
                    "moves": self.records("task.status")?,
                    "questions": self.questions()?,
                });
                return Err(format!("not so: {what}; {found}").into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// The status of the Batch or Task `key`, by the index.
    pub fn status_of(&self, key: &str) -> Result<Option<String>, Box<dyn Error>> {
        let kind = if key.starts_with("BAT") {
            EntityKind::Batch
        } else {
            EntityKind::Task
        };
        let state = &self.running()?.state;
        Ok(state.read(|index| index.moved_status(kind, key).map(str::to_owned)))
    }

    /// Waits until the Batch or Task `key` has the status `status`.
    pub fn reaches(&self, key: &str, status: &str) -> TestResult {
        self.until(&format!("{key} is {status}"), || {
            Ok(self.status_of(key)?.as_deref() == Some(status))
        })
    }

    /// Waits until the Task `number` has its step `name`.
    pub fn steps_to(&self, number: u32, name: &str) -> TestResult {
        self.until(name, || Ok(!self.steps(number, name)?.is_empty()))
    }

    /// Waits until a notice of the code `code` stands, and returns its text.
    pub fn notice(&self, code: &str) -> Result<String, Box<dyn Error>> {
        let text = || -> Result<Option<String>, Box<dyn Error>> {
            let standing = self.notices()?.into_iter();
            Ok(standing
                .filter_map(|(of, text)| (of == code).then_some(text))
                .next())
        };
        self.until(code, || Ok(text()?.is_some()))?;
        text()?.ok_or_else(|| "it is gone".into())
    }

    /// The code and the text of each notice that stands.
    pub fn notices(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        self.running()?.state.read(|index| {
            let runs = index.runs_loaded().ok_or("the run stream is not read")?;
            let notices = index.notices(runs).values();
            Ok(notices
                .map(|notice| (notice.code.clone(), notice.text.clone()))
                .collect())
        })
    }

    /// The data of each record of `kind` in the logs, in order.
    pub fn records(&self, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut found = Vec::new();
        for file in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
            for line in fs::read_to_string(file?.path())?.split_inclusive('\n') {
                // The writer may be in the middle of the last one.
                if !line.ends_with('\n') {
                    continue;
                }
                let mut record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind {
                    found.push(record["data"].take());
                }
            }
        }
        Ok(found)
    }

    /// The `ref` of each step `name` of the Task `number`.
    pub fn steps(&self, number: u32, name: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let steps = self.records("batch.step")?.into_iter();
        Ok(steps
            .filter(|step| step["step"] == name && step["task"] == task(number).as_str())
            .map(|mut step| step["ref"].take())
            .collect())
    }

    /// The keys of the Runs that were made.
    pub fn runs(&self) -> Result<Vec<String>, Box<dyn Error>> {
        let rows = self.records("entity.created")?.into_iter();
        Ok(rows
            .filter(|row| row["entity"]["kind"] == "run")
            .map(|row| row["entity"]["key"].to_string())
            .collect())
    }

    /// Takes the first record of `kind` that `is` names out of its log, and
    /// all after it there, as if the hub had stopped before it wrote that one.
    /// No hub may run.
    pub fn lose(&self, kind: &str, is: impl Fn(&Value) -> bool) -> TestResult {
        assert!(self.running.is_none(), "a hub runs");
        for file in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
            let path = file?.path();
            let mut at = 0;
            for line in fs::read_to_string(&path)?.split_inclusive('\n') {
                let record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind && is(&record["data"]) {
                    let log = fs::OpenOptions::new().write(true).open(&path)?;
                    return Ok(log.set_len(u64::try_from(at)?)?);
                }
                at += line.len();
            }
        }
        Err(format!("no such record of {kind}").into())
    }

    /// [`Self::lose`] for the step `name` of the Task `number`.
    pub fn lose_step(&self, number: u32, name: &str) -> TestResult {
        self.lose("batch.step", |step| {
            step["step"] == name && step["task"] == task(number).as_str()
        })
    }

    /// [`Self::lose`] for the move of the Task `number` to `status`.
    pub fn lose_move(&self, number: u32, status: &str) -> TestResult {
        self.lose("task.status", |moved| {
            moved["status"] == status && moved["task"] == task(number).as_str()
        })
    }

    /// The answer to `operation` with `params`, for the repository.
    pub fn call(&self, operation: &str, mut params: Value) -> Result<Value, Value> {
        params["cwd"] = json!(self.main);
        let Running { runtime, hub, .. } =
            self.running().map_err(|error| json!(error.to_string()))?;
        let params = Call {
            hub: Arc::clone(hub),
            params,
        };
        runtime
            .block_on(hub.dispatch.call(operation, params))
            .map_err(|error| json!(format!("{error:?}")))
    }

    /// The worktree of the Task `number`.
    pub fn tree(&self, number: u32) -> PathBuf {
        self.repo.worktree(&task(number).to_lowercase())
    }

    /// The hub's own folder `kind` of the repository.
    pub fn runtime(&self, kind: RuntimeKind) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(kind)?)
    }

    /// What the workers of the Task `number` were told, one line each.
    pub fn told(&self, number: u32) -> Result<Vec<String>, Box<dyn Error>> {
        self.lines(&format!("told-{}", task(number).to_lowercase()))
    }

    /// The commits the gates of the Task `number` ran on in its worktree.
    pub fn gated(&self, number: u32) -> Result<Vec<String>, Box<dyn Error>> {
        self.lines(&format!("gated-{}", task(number).to_lowercase()))
    }

    fn lines(&self, file: &str) -> Result<Vec<String>, Box<dyn Error>> {
        let text = fs::read_to_string(self.folder().join(file))?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// The Run homes that are there.
    pub fn homes(&self) -> Result<usize, Box<dyn Error>> {
        Ok(fs::read_dir(self.base.join("hub").join("runs"))?.count())
    }

    /// Waits until the Batch is COMPLETED and checks that each of its
    /// `tasks` Tasks has one commit that landed once, that its gates ran on
    /// that commit alone, and that one audit came to a verdict.
    pub fn is_done_once(&self, tasks: u32) -> TestResult {
        self.reaches("BAT-0001", "COMPLETED")?;
        for number in 1..=tasks {
            assert_eq!(
                self.status_of(&task(number))?.as_deref(),
                Some("COMPLETED"),
                "{}",
                task(number)
            );
            let committed = self.steps(number, "committed")?;
            let landed = self.steps(number, "landed")?;
            let (commits, landings) = (committed.len(), landed.len());
            assert_eq!((commits, landings), (1, 1), "{committed:?} {landed:?}");
            assert_eq!(landed[0]["source"], committed[0]["sha"]);
            for on in self.gated(number)? {
                assert_eq!(committed[0]["sha"], on.as_str());
            }
        }
        let commits = git(&self.main, &["rev-list", "--count", "HEAD"])?;
        assert_eq!(commits, (tasks + 1).to_string());
        assert_eq!(git(&self.main, &["status", "--porcelain"])?, "");
        let audited = self.records("batch.step")?.into_iter();
        let audited: Vec<Value> = audited.filter(|step| step["step"] == "audited").collect();
        assert_eq!(audited.len(), 1, "{audited:?}");
        Ok(())
    }
}

impl Drop for Fixture {
    /// Ends what still waits, whichever way the test ends.
    fn drop(&mut self) {
        if self.running.is_some() {
            let _ = self.stop();
        }
        let held = fs::read_dir(self.folder()).into_iter().flatten().flatten();
        for file in held {
            if file.file_name().to_string_lossy().starts_with("hold-") {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}
