//! The audit of a landed Batch as the hub runs it: what the auditor is told and
//! where it reads, what the hub makes of its summary, and what a repeat leaves.
//!
//! Gates run on Linux only, and so do these tests. The jail is off, and a
//! scripted auditor stands in for the Agent SDK worker; that an auditor cannot
//! write where it reads is shown beside the supervisor.
#![cfg(target_os = "linux")]

use std::error::Error;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use eawf_git::worktree::WorktreeError;
use eawf_hub::jail::gates::GateError;
use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::scheduler::audit::{AuditError, audit};
use eawf_hub::scheduler::queue::Scheduler;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::claude_sdk::Install;
use eawf_hub::worker::supervise::{Launcher, WorkerProgram, Workers};
use eawf_jail::Confinement;
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, LocalKind, Repo, RuntimeKind};
use eawf_model::finding::{FindingDisposition, FindingSeverity};
use eawf_store::log::NewRecord;
use eawf_store::record::{AuditedRef, Body, FindingRecorded, ObjectId, Verdict, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// How long a test waits for what a hub on a loaded machine does; the test
/// runner has limits of its own.
const WAIT: Duration = Duration::from_secs(60);

/// Asks `is_there` until it says so.
async fn until(
    what: &str,
    mut is_there: impl AsyncFnMut() -> Result<bool, Box<dyn Error>>,
) -> TestResult {
    let deadline = std::time::Instant::now() + WAIT;
    while !is_there().await? {
        if std::time::Instant::now() > deadline {
            return Err(format!("{what} did not come").into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

const BATCH: &str = "BAT-0001";

/// The Agent SDK version the made-up install has.
const SDK: &str = "0.3.354";

/// What a worker said about its own work, which no auditor may see.
const CLAIM: &str = "the worker says that all is well";

/// A user layer that sets the Claude login.
const CLAUDE: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n";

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

/// The fake worker, in the folder of the binaries under test.
fn fake_worker() -> Result<PathBuf, Box<dyn Error>> {
    let eawfd = PathBuf::from(env!("CARGO_BIN_EXE_eawfd"));
    let folder = eawfd.parent().ok_or("no parent")?;
    Ok(eawf_testkit::binary::sibling("fake-worker", folder)?)
}

/// An install of the Agent SDK worker in `base` whose worker is a shell
/// script: it notes in `folder` where it runs, then plays the auditor there.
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
    fs::write(
        bundle.join("worker-claude.mjs"),
        format!(
            "git rev-parse HEAD >> '{folder}/seen'\n\
             git status --porcelain --ignored >> '{folder}/seen'\n\
             if [ -e '{folder}/meddle' ]; then echo changed > src/a; fi\n\
             if [ -e '{folder}/mute' ]; then rm '{folder}/mute'; exit 9; fi\n\
             while [ -e '{folder}/hold' ]; do sleep 0.02; done\n\
             if [ -e '{folder}/redirect' ]; then echo 'gitdir: /nowhere' > .git; fi\n\
             if [ -e '{folder}/blocked' ]; then\n\
             rm '{folder}/blocked'\n\
             '{worker}' audit '{folder}' | sed 's/\"verdict\":\"pass\"/\"verdict\":\"blocked\"/'\n\
             exit\nfi\n\
             exec '{worker}' audit '{folder}'\n",
            folder = folder.display(),
            worker = fake_worker()?.display(),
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

/// A Milestone branch `feature/abc` with one landed Batch of two Tasks, and a
/// hub whose auditor is scripted.
struct Fixture {
    root: TempDir,
    main: PathBuf,
    repo: Repo,
    hub: Arc<Hub>,
    state: Arc<RepoState>,
    base: ObjectId,
    head: ObjectId,
}

/// A hub over the repository `main` in `root` under the user layer `layer`,
/// with the workers changed by `adjust`, and its state of that repository.
async fn hub(
    root: &Path,
    main: &Path,
    layer: &str,
    adjust: impl FnOnce(&mut Workers),
) -> Result<(Arc<Hub>, Arc<RepoState>), Box<dyn Error>> {
    let instance = Instance::parse(&format!("audit-{}", std::process::id()))?;
    let identity = Identity::running(instance.clone(), root.join("hub"));
    let mut workers = Workers::host(&identity);
    workers.operator_home = root.join("operator");
    workers.env.clear();
    workers.env.insert("PATH".into(), "/usr/bin:/bin".into());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        let profile = std::path::absolute(profile)?;
        let name = "LLVM_PROFILE_FILE".into();
        workers.env.insert(name, profile.into_os_string());
    }
    workers.user_config = root.join("config.toml");
    workers.claude_token = root.join("token");
    workers.confinement = Confinement::Off;
    workers.claude_sdk = install(root, &root.join("auditor"))?;
    fs::create_dir_all(&workers.operator_home)?;
    fs::write(&workers.user_config, layer)?;
    fs::write(&workers.claude_token, "made-up-token")?;
    adjust(&mut workers);
    let settings = Settings::new(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance,
    });
    // No memory is free while this file is there.
    let full = root.join("full");
    let hub = Arc::new(Hub::new(HubParts {
        workers,
        scheduler: Scheduler::new(move || Ok(if full.exists() { 0 } else { u64::MAX })),
        ..HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(identity),
        )
    }));
    let state = repo_for(&hub, main)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    Ok((hub, state))
}

/// A gate of the Task that holds it: its id and a shell script.
type Gate = (&'static str, &'static str);

impl Fixture {
    /// A fixture whose gates pass.
    async fn new() -> Result<Self, Box<dyn Error>> {
        Self::with(
            &[("G-01", "true"), ("G-02", "true")],
            "claude",
            CLAUDE,
            |_| (),
        )
        .await
    }

    /// A fixture whose first Task has `gates`, all named by its criterion
    /// `c1`, whose Runs were launched on `provider`, under the user layer
    /// `layer` and with the workers changed by `adjust`.
    async fn with(
        gates: &[Gate],
        provider: &str,
        layer: &str,
        adjust: impl FnOnce(&mut Workers),
    ) -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let main = base.join("main");
        fs::create_dir_all(main.join("src"))?;
        fs::create_dir_all(base.join("auditor"))?;
        git(&main, &["init", "--quiet", "--initial-branch=feature/abc"])?;
        let hooks = main.join(".git/hooks");
        for (name, value) in [
            ("user.name", "eawf fixture"),
            ("user.email", ""),
            ("maintenance.auto", "false"),
            ("core.hooksPath", &*hooks.to_string_lossy()),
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
        let commit = |text: &str| -> Result<ObjectId, Box<dyn Error>> {
            git(&main, &["add", "--all"])?;
            git(&main, &["commit", "--quiet", "-m", text])?;
            Ok(ObjectId::try_from(git(&main, &["rev-parse", "HEAD"])?)?)
        };
        let from = commit("before the Batch")?;
        fs::write(main.join("src/a"), "after\n")?;
        fs::write(main.join("src/b"), "new\n")?;
        let head = commit("the Batch")?;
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
        let (hub, state) = hub(&base, &main, layer, adjust).await?;
        let fixture = Self {
            root,
            main,
            repo,
            hub,
            state,
            base: from,
            head,
        };
        fixture.plan(gates).await?;
        for (number, sha) in [(1, &fixture.base), (2, &fixture.head)] {
            fixture.land(number, sha, provider).await?;
        }
        Ok(fixture)
    }

    /// Writes one record of `kind`, as the log has it.
    async fn write(&self, kind: &str, data: Value) -> TestResult {
        let body = match kind {
            "plan.applied" => Body::PlanApplied(serde_json::from_value(data)?),
            "entity.created" => Body::EntityCreated(serde_json::from_value(data)?),
            "run.launch" => Body::RunLaunch(serde_json::from_value(data)?),
            "run.report" => Body::RunReport(serde_json::from_value(data)?),
            "batch.step" => Body::BatchStep(serde_json::from_value(data)?),
            "entity.status" => Body::EntityStatus(serde_json::from_value(data)?),
            other => return Err(format!("the fixture writes no {other}").into()),
        };
        self.record(body).await
    }

    async fn record(&self, body: Body) -> TestResult {
        let actor = "hub".to_owned();
        self.state.submit(NewRecord { actor, body })?.await?;
        Ok(())
    }

    /// Plans the Batch of ABC-0001 with `gates`, ABC-0002 with none and the
    /// cancelled ABC-0003, after the Batch BAT-0003 and before BAT-0002.
    async fn plan(&self, gates: &[Gate]) -> TestResult {
        let ids: Vec<&str> = gates.iter().map(|(id, _)| *id).collect();
        let gates: Vec<Value> = gates
            .iter()
            .map(|(id, script)| json!({"id": id, "argv": ["sh", "-c", script]}))
            .collect();
        let task = |key: &str, criteria: Value, gates: Value| {
            json!({
                "key": key, "title": format!("title of {key}"), "kind": "feature",
                "origin": null, "intent": format!("intent of {key}"), "criteria": criteria,
                "write_claims": ["src"], "batch": BATCH, "gates": gates, "status": "COMPLETED",
            })
        };
        let mut cancelled = task("ABC-0003", json!([]), json!([]));
        cancelled["status"] = json!("CANCELLED");
        self.write(
            "plan.applied",
            json!({
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": "feature/abc", "base": self.base.as_str(),
                },
                "batches": [
                    {"key": "BAT-0003", "milestone": "MLS-0001", "status": "COMPLETED", "title": "a"},
                    {"key": BATCH, "milestone": "MLS-0001", "status": "ACTIVE", "title": "b"},
                    {"key": "BAT-0002", "milestone": "MLS-0001", "status": "ACTIVE", "title": "c"},
                ],
                "tasks": [
                    task(
                        "ABC-0001",
                        json!([
                            {"id": "c1", "text": "the gates pass", "gate_ids": ids},
                            {"id": "c2", "text": "the text is new", "gate_ids": []},
                        ]),
                        json!(gates),
                    ),
                    task(
                        "ABC-0002",
                        json!([{"id": "c1", "text": "there is a b", "gate_ids": []}]),
                        json!([]),
                    ),
                    cancelled,
                ],
                "cancelled": [],
            }),
        )
        .await
    }

    /// Writes what the Run `number` of the Task `number` left when its commit
    /// `sha` landed, launched on `provider`.
    async fn land(&self, number: u32, sha: &ObjectId, provider: &str) -> TestResult {
        let (task, run) = (format!("ABC-{number:04}"), format!("RUN-{number:08}"));
        let digest = format!("sha256:{}", "0".repeat(64));
        self.write(
            "entity.created",
            json!({
                "request": {
                    "operation": "runtime.task.dispatch", "idempotency_key": format!("run-{number}"),
                    "digest": digest,
                },
                "entity": {"kind": "run", "row": {
                    "key": run, "task_key": task, "job_key": null, "status": "COMPLETED",
                    "exit_class": null, "salvaged": false, "retry_of": null,
                    "interrupted_cause": null, "worktree_disposition": null,
                }},
            }),
        )
        .await?;
        self.launch(&run, provider).await?;
        self.write(
            "run.report",
            json!({"run": run, "report": {
                "verdict": "pass", "criteria": [], "changed_paths": [], "artifacts": [],
                "followups": [], "summary": CLAIM, "question_set": null,
            }}),
        )
        .await?;
        self.landed(number, sha, number).await
    }

    /// Writes that the Run `run` was launched on `provider`.
    async fn launch(&self, run: &str, provider: &str) -> TestResult {
        let digest = format!("sha256:{}", "0".repeat(64));
        self.write(
            "run.launch",
            json!({
                "run": run, "selector": "implement", "provider": provider, "driver": null,
                "model": "m", "effort_requested": "high", "max_turns": null, "fallback": null,
                "auth": "subscription", "rules_digest": digest, "rules_bytes": 0,
                "memory_ids": [], "memory_digest": digest, "memory_bytes": 0,
                "policy_digest": digest,
            }),
        )
        .await
    }

    /// Writes that the commit `sha` of the Task `number` landed at `second`.
    async fn landed(&self, number: u32, sha: &ObjectId, second: u32) -> TestResult {
        self.write(
            "batch.step",
            json!({
                "batch": BATCH, "task": format!("ABC-{number:04}"),
                "run": format!("RUN-{number:08}"), "step": "landed",
                "ref": {"sha": sha.as_str(), "source": sha.as_str(), "onto": self.base.as_str()},
                "at": format!("2026-01-01T00:00:0{second}.000Z"),
            }),
        )
        .await
    }

    fn folder(&self) -> PathBuf {
        self.root.path().join("auditor")
    }

    /// Has the auditor Run `number` of this fixture report `summary`.
    fn says(&self, number: u32, summary: &Value) -> TestResult {
        let file = self.folder().join(format!("summary-{number}"));
        Ok(fs::write(file, summary.to_string())?)
    }

    /// The Run contract of the auditor Run `number`.
    fn told(&self, number: u32) -> Result<Value, Box<dyn Error>> {
        let text = fs::read_to_string(self.folder().join(format!("told-{number}")))?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Audits `round` of the Batch at its head.
    async fn audit(&self, round: u32) -> Result<AuditedRef, AuditError> {
        let round = NonZeroU32::new(round).unwrap_or(NonZeroU32::MIN);
        let batch = BATCH
            .parse()
            .map_err(|_| AuditError::Internal("key".to_owned()))?;
        audit(&self.hub, &self.state, &batch, round, &self.head).await
    }

    /// The data of each record of `kind` in the logs, in order.
    fn records(&self, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))?
            .map(|file| file.map(|file| file.path()))
            .collect::<Result<_, _>>()?;
        files.sort();
        let mut found = Vec::new();
        for file in files {
            for line in fs::read_to_string(&file)?.lines() {
                let mut record: Value = serde_json::from_str(line)?;
                if record["kind"] == kind {
                    found.push(record["data"].take());
                }
            }
        }
        Ok(found)
    }

    /// The rows created with the operation `operation`.
    fn created(&self, operation: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let rows = self.records("entity.created")?.into_iter();
        Ok(rows
            .filter(|row| row["request"]["operation"] == operation)
            .map(|mut row| row["entity"]["row"].take())
            .collect())
    }

    fn auditor_runs(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        self.created("batch.audit")
    }

    /// The `audited` steps in the log.
    fn audited(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let steps = self.records("batch.step")?.into_iter();
        Ok(steps.filter(|step| step["step"] == "audited").collect())
    }

    /// The findings of the Batch as the hub holds them.
    fn findings(&self) -> Result<Vec<FindingRecorded>, Box<dyn Error>> {
        let scope = format!("eawf://ABC/batch/{BATCH}").parse()?;
        Ok(self.state.read(|index| index.findings(&scope).to_vec()))
    }

    /// Asserts that no audit left a worktree, a branch or a commit, and that
    /// no Task moved.
    fn assert_untouched(&self) -> TestResult {
        let worktrees = git(&self.main, &["worktree", "list", "--porcelain"])?;
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        let branches = git(&self.main, &["for-each-ref", "--format=%(refname)"])?;
        assert_eq!(branches, "refs/heads/feature/abc");
        assert_eq!(git(&self.main, &["rev-parse", "HEAD"])?, self.head.as_str());
        assert!(self.records("entity.status")?.iter().all(|moved| {
            moved.get("task").is_none() && !moved.to_string().contains("\"ABC-000")
        }));
        Ok(())
    }
}

/// The summary of an auditor that calls `criteria` met and has `findings`.
fn summary(criteria: &[(&str, &str)], findings: Value) -> Value {
    let criteria: Vec<Value> = criteria
        .iter()
        .map(|(task, criterion)| {
            json!({"task": task, "criterion": criterion, "outcome": "met", "evidence": "src/a:1"})
        })
        .collect();
    json!({"criteria": criteria, "findings": findings})
}

/// Every criterion of the Batch.
const ALL: [(&str, &str); 3] = [("ABC-0001", "c1"), ("ABC-0001", "c2"), ("ABC-0002", "c1")];

fn defect(severity: &str) -> Value {
    json!([{
        "task": "ABC-0002", "criterion": null, "kind": "defect", "severity": severity,
        "paths": ["src/b"], "evidence": "src/b:1 is empty",
    }])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_tells_the_auditor_the_criteria_gates_and_range_and_passes() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!((audited.round, &audited.commit), (1, &fixture.head));
    assert!(audited.failed.is_empty());
    assert_eq!(audited.audit_run.as_str(), "RUN-00000003");
    let told = fixture.told(1)?;
    let prompt = told["prompt"].as_str().ok_or("no prompt")?;
    for part in [
        "the gates pass",
        "the text is new",
        "there is a b",
        "intent of ABC-0001",
        "intent of ABC-0002",
        "\"G-01\": passed",
        "\"G-02\": passed",
        "RUN-00000003/ABC-0001/G-01.txt",
        "src/b",
        &format!("{}..{}", fixture.base.as_str(), fixture.head.as_str()),
    ] {
        assert!(prompt.contains(part), "{part:?} is not in {prompt}");
    }
    assert!(!told.to_string().contains(CLAIM), "{told}");
    assert!(!prompt.contains("ABC-0003"), "{prompt}");
    let worktree = fixture.repo.worktree("audit-bat-0001");
    assert_eq!(told["cwd"], json!(worktree));
    assert_eq!(told["tools"], json!(["Glob", "Grep", "Read"]));
    // A clean tree prints nothing below its commit.
    let seen = fs::read_to_string(fixture.folder().join("seen"))?;
    assert_eq!(seen.trim_end(), fixture.head.as_str());
    assert_eq!(fixture.audited()?.len(), 1);
    assert!(fixture.findings()?.is_empty());
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_fails_on_a_major_defect_and_records_it() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, defect("major")))?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Fail);
    let findings = fixture.findings()?;
    assert_eq!(findings.len(), 1, "{findings:?}");
    let finding = &findings[0].finding;
    assert_eq!(finding.id.as_str(), "R1-01");
    assert_eq!(finding.disposition, FindingDisposition::Open);
    assert_eq!(finding.severity, FindingSeverity::Major);
    assert!(fixture.created("batch.audit.backlog")?.is_empty());
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_puts_a_minor_defect_off_as_one_draft_task_and_passes() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, defect("minor")))?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Pass);
    let tasks = fixture.created("batch.audit.backlog")?;
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["key"], "ABC-0004");
    assert_eq!(tasks[0]["status"], "DRAFT");
    assert_eq!(tasks[0]["kind"], "fix");
    assert!(tasks[0]["batch"].is_null(), "{tasks:?}");
    let findings = fixture.findings()?;
    let dispositions: Vec<_> = findings.iter().map(|one| one.finding.disposition).collect();
    assert_eq!(dispositions, [FindingDisposition::Deferred]);
    Ok(())
}

/// A user layer with a login for each provider.
fn both() -> String {
    format!("{CLAUDE}[accounts.codex]\nauth = \"subscription\"\n")
}

/// The files that hold the logins, as a shell script sees them.
const CLAUDE_LOGIN: &str = "token";
const CODEX_LOGIN: &str = "operator/.codex/auth.json";

impl Fixture {
    /// A fixture where both providers can start a worker and are signed in,
    /// whose Runs were launched on `provider`, and whose gate takes the login
    /// files `lost` away. The worker is the scripted auditor, which speaks for
    /// Claude only, after `script`.
    async fn of_two(provider: &str, lost: &[&str], script: &str) -> Result<Self, Box<dyn Error>> {
        // The gate runs in `<root>/main/.ea/worktrees/<name>`.
        let gone: Vec<String> = lost
            .iter()
            .map(|file| format!("rm ../../../../{file}"))
            .collect();
        let gate: &'static str = match gone.join(" && ") {
            none if none.is_empty() => "true",
            some => some.leak(),
        };
        let worker = fake_worker()?;
        // A Run falls back to no provider but the one an audit tries first, so
        // only the audit's own choice takes it to the provider of the work.
        let first = if provider == "claude" {
            "codex"
        } else {
            "claude"
        };
        let layer = format!(
            "{}[hub]\nmax_runs = 1\n[routing]\nfallback = {{ on = [\"unavailable\"], to = [\"{first}\"] }}\n",
            both()
        );
        let fixture = Self::with(&[("G-01", gate)], provider, &layer, |workers| {
            let folder = workers.claude_token.with_file_name("auditor");
            let script = format!(
                "cd '{}'; {script}\nexec \"$0\" audit . < /dev/null",
                folder.display()
            );
            workers.launcher = Launcher::Program(WorkerProgram {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into(), worker.into_os_string()],
                folders: Vec::new(),
                contract: None,
            });
        })
        .await?;
        let codex = fixture.root.path().join(CODEX_LOGIN);
        fs::create_dir_all(codex.parent().ok_or("no parent")?)?;
        fs::write(codex, "{\"tokens\": {}}")?;
        for number in 1..=4 {
            fixture.says(number, &summary(&ALL, json!([])))?;
        }
        Ok(fixture)
    }

    fn sign_out(&self, login: &str) -> TestResult {
        Ok(fs::remove_file(self.root.path().join(login))?)
    }

    /// The auditor Runs that were launched, each with its provider.
    fn launched(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        let auditors = self.auditor_runs()?;
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        Ok(self
            .records("run.launch")?
            .iter()
            .filter(|one| auditors.iter().any(|run| run["key"] == one["run"]))
            .map(|one| (text(&one["run"]), text(&one["provider"])))
            .collect())
    }

    /// The records of the notice `cause` about the Batch: the text of each, and
    /// `None` for one that clears it.
    fn told_of(&self, cause: &str) -> Result<Vec<Option<String>>, Box<dyn Error>> {
        let key = format!("{cause}:eawf://ABC/batch/{BATCH}");
        let notices = self.records("notice")?.into_iter();
        Ok(notices
            .filter(|one| one["key"] == key.as_str())
            .map(|one| {
                let text = one["text"].as_str().map(str::to_owned);
                text.filter(|_| one["cleared"] != true)
            })
            .collect())
    }

    /// The texts of the notices that no login can audit the Batch.
    fn login_notices(&self) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(self
            .told_of("login_missing")?
            .into_iter()
            .flatten()
            .collect())
    }

    /// Lets `runs` Runs work at a time, where the user layer names a limit.
    fn allow(&self, runs: u32) -> TestResult {
        let file = self.root.path().join("config.toml");
        let lines = fs::read_to_string(&file)?;
        let lines = lines.lines().map(|line| {
            if line.starts_with("max_runs = ") {
                format!("max_runs = {runs}\n")
            } else {
                format!("{line}\n")
            }
        });
        // In one step, as the hub reads the file at any time.
        let next = file.with_extension("next");
        fs::write(&next, lines.collect::<String>())?;
        Ok(fs::rename(next, file)?)
    }

    /// Cancels the Run `run` as the operator does.
    async fn cancel(&self, run: &str) -> TestResult {
        let params = json!({"run": run, "control": "cancel", "idempotency_key": "stop"});
        self.call("runtime.run.control.request", params).await?;
        Ok(())
    }

    /// Waits for the first pause of a login.
    async fn paused(&self) -> TestResult {
        until("the pause of the login", async || {
            Ok(!self.records("login.paused")?.is_empty())
        })
        .await
    }
}

fn runs(launched: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(run, provider): &(&str, &str)| ((*run).to_owned(), (*provider).to_owned());
    launched.iter().map(owned).collect()
}

/// Audits `fixture` where only Codex can, whose protocol the scripted auditor
/// does not speak: both its Runs give no report.
async fn on_codex(fixture: &Fixture) -> TestResult {
    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;
    assert!(matches!(error, AuditError::Unreadable { .. }), "{error}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_runs_on_the_provider_that_did_not_do_the_work() -> TestResult {
    let fixture = Fixture::of_two("codex", &[], "").await?;
    assert_eq!(fixture.audit(1).await?.verdict, Verdict::Pass);
    assert_eq!(fixture.launched()?, runs(&[("RUN-00000003", "claude")]));

    let fixture = Fixture::of_two("claude", &[], "").await?;
    on_codex(&fixture).await?;
    let twice = [("RUN-00000003", "codex"), ("RUN-00000004", "codex")];
    assert_eq!(fixture.launched()?, runs(&twice));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_runs_on_the_provider_of_the_work_when_the_other_is_not_signed_in() -> TestResult
{
    let fixture = Fixture::of_two("claude", &[], "").await?;
    fixture.sign_out(CODEX_LOGIN)?;
    let audited = fixture.audit(1).await?;
    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(audited.audit_run.as_str(), "RUN-00000003");
    assert_eq!(fixture.launched()?, runs(&[("RUN-00000003", "claude")]));
    assert!(fixture.login_notices()?.is_empty());

    let fixture = Fixture::of_two("codex", &[], "").await?;
    fixture.sign_out(CLAUDE_LOGIN)?;
    on_codex(&fixture).await?;
    assert_eq!(fixture.launched()?[0].1, "codex");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_goes_to_the_other_provider_when_a_login_is_lost_before_the_start() -> TestResult
{
    let fixture = Fixture::of_two("claude", &[CODEX_LOGIN], "").await?;
    let audited = fixture.audit(1).await?;
    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(audited.audit_run.as_str(), "RUN-00000004");
    assert_eq!(fixture.launched()?.last().ok_or("no launch")?.1, "claude");

    let fixture = Fixture::of_two("codex", &[CLAUDE_LOGIN], "").await?;
    on_codex(&fixture).await?;
    assert_eq!(fixture.auditor_runs()?.len(), 3);
    assert_eq!(fixture.launched()?.last().ok_or("no launch")?.1, "codex");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_is_login_missing_with_a_notice_when_no_provider_is_signed_in() -> TestResult {
    let both = [CODEX_LOGIN, CLAUDE_LOGIN];
    for (lost, runs) in [(&[][..], 0), (&both[..], 1)] {
        let fixture = Fixture::of_two("claude", lost, "").await?;
        if lost.is_empty() {
            fixture.sign_out(CODEX_LOGIN)?;
            fixture.sign_out(CLAUDE_LOGIN)?;
        }

        let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

        assert!(matches!(error, AuditError::LoginMissing { .. }), "{error}");
        let text = error.to_string();
        assert!(text.starts_with("login_missing: "), "{text}");
        for once in ["login_missing", "sign in", "eawf setup --claude-token"] {
            assert_eq!(text.matches(once).count(), 1, "{once}: {text}");
        }
        assert_eq!(fixture.login_notices()?, [text]);
        assert_eq!(fixture.auditor_runs()?.len(), runs);
        assert!(fixture.audited()?.is_empty());
        fixture.assert_untouched()?;
    }
    Ok(())
}

/// The token file is still there, so only the failed Run tells that the login
/// is of no more use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_leaves_a_login_that_its_own_run_found_expired() -> TestResult {
    let script = "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
                  exec \"$0\" auth_failure < /dev/null\nfi";
    let fixture = Fixture::of_two("codex", &[], script).await?;

    on_codex(&fixture).await?;

    let launched = fixture.launched()?;
    let moved = [
        ("RUN-00000003", "claude"),
        ("RUN-00000004", "codex"),
        ("RUN-00000005", "codex"),
    ];
    assert_eq!(launched, runs(&moved));
    Ok(())
}

/// The auditor waits for the one place in the pool, on Claude, while the Run
/// that has it hears that the Claude login is limited for hours.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_leaves_a_login_that_is_limited_while_it_waits() -> TestResult {
    let script = "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
                  while [ -e hold ]; do sleep 0.02; done\n\
                  \"$0\" rate_limit < /dev/null | sed -n \
                  -e 's/\"resetsAt\":[0-9]*/\"resetsAt\":4102444800/' -e '1,/rate_limit_event/p'\n\
                  while [ -e place ]; do sleep 0.02; done\nexit 3\nfi";
    let fixture = Fixture::of_two("codex", &[], script).await?;
    let (hold, place) = (
        fixture.folder().join("hold"),
        fixture.folder().join("place"),
    );
    fs::write(&hold, "")?;
    fs::write(&place, "")?;
    assert_eq!(fixture.other_work().await?, "RUN-00000003");
    let limits = async {
        fixture.queued(&["RUN-00000004"]).await?;
        fs::remove_file(&hold)?;
        let ended = |one: &Value| one["status"] == "CANCELLED";
        fixture
            .wait_for("run.status", "RUN-00000004", ended)
            .await?;
        Ok::<_, Box<dyn Error>>(fs::remove_file(&place)?)
    };

    let (audited, limited) = tokio::join!(fixture.audit(1), limits);
    limited?;

    assert!(
        matches!(audited, Err(AuditError::Unreadable { .. })),
        "{audited:?}"
    );
    let launched = fixture.launched()?;
    assert!(!launched.is_empty());
    assert!(launched.iter().all(|(_, on)| on == "codex"), "{launched:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_leaves_a_login_that_a_run_found_expired() -> TestResult {
    let script = "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
                  exec \"$0\" auth_failure < /dev/null\nfi";
    let fixture = Fixture::of_two("codex", &[], script).await?;
    assert_eq!(fixture.other_work().await?, "RUN-00000003");
    fixture.paused().await?;

    on_codex(&fixture).await?;

    let launched = fixture.launched()?;
    assert!(!launched.is_empty());
    assert!(launched.iter().all(|(_, on)| on == "codex"), "{launched:?}");
    Ok(())
}

/// A shell command that plays a worker whose login is limited until `reset`,
/// a Unix time in seconds.
fn limited_until(reset: &str) -> String {
    format!(
        "\"$0\" rate_limit < /dev/null | sed -e 's/\"resetsAt\":[0-9]*/\"resetsAt\":{reset}/'; exit 3"
    )
}

/// The limit is over when the Run ends, so no pause leads the audit away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_tries_the_other_provider_after_a_limit_that_is_over() -> TestResult {
    let script = format!(
        "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n{}\nfi",
        limited_until("1000")
    );
    let fixture = Fixture::of_two("codex", &[], &script).await?;

    on_codex(&fixture).await?;

    let moved = [
        ("RUN-00000003", "claude"),
        ("RUN-00000004", "codex"),
        ("RUN-00000005", "codex"),
    ];
    assert_eq!(fixture.launched()?, runs(&moved));
    Ok(())
}

/// Only Claude is signed in, and it is limited each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_out_of_moves_tells_it_once_and_clears_it_with_a_login() -> TestResult {
    let script = format!("if [ -e limited ]; then\n{}\nfi", limited_until("1000"));
    let fixture = Fixture::of_two("codex", &[], &script).await?;
    fixture.sign_out(CODEX_LOGIN)?;
    let limited = fixture.folder().join("limited");
    fs::write(&limited, "")?;

    for audits in 1..=2 {
        let error = fixture.audit(1).await.err().ok_or("the audit decided")?;
        assert!(
            matches!(&error, AuditError::OutOfMoves { runs: 4, .. }),
            "{error}"
        );
        assert_eq!(fixture.auditor_runs()?.len(), audits * 4);
        assert_eq!(fixture.told_of("rate_limited")?, [Some(error.to_string())]);
    }
    assert!(fixture.login_notices()?.is_empty());

    fs::remove_file(&limited)?;
    assert_eq!(fixture.audit(1).await?.verdict, Verdict::Pass);
    let told = fixture.told_of("rate_limited")?;
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[1], None);
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_without_a_login_tells_it_once_and_clears_it_with_one() -> TestResult {
    let fixture = Fixture::of_two("codex", &[], "").await?;
    let token = fixture.root.path().join(CLAUDE_LOGIN);
    let kept = fs::read(&token)?;
    fixture.sign_out(CODEX_LOGIN)?;
    fixture.sign_out(CLAUDE_LOGIN)?;
    for _ in 0..3 {
        let refused = fixture.audit(1).await;
        assert!(
            matches!(refused, Err(AuditError::LoginMissing { .. })),
            "{refused:?}"
        );
    }
    assert_eq!(fixture.told_of("login_missing")?.len(), 1);

    fs::write(&token, kept)?;
    assert_eq!(fixture.audit(1).await?.verdict, Verdict::Pass);

    let told = fixture.told_of("login_missing")?;
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[1], None);
    Ok(())
}

/// Audits that end in turn for a limit, for no login, by a cancel and with no
/// report: each leaves only the notice that still holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit_repeat_keeps_only_the_login_notice_that_still_holds() -> TestResult {
    let script = format!(
        "if [ -e limited ]; then\n{}\nfi\n\
         if [ -e waits ]; then read -r contract; read -r cancel; fi\nexit 3",
        limited_until("1000")
    );
    let fixture = Fixture::of_two("codex", &[], &script).await?;
    let token = fixture.root.path().join(CLAUDE_LOGIN);
    let kept = fs::read(&token)?;
    fixture.sign_out(CODEX_LOGIN)?;
    // Of the limit and of the missing login, whether each notice stands, and
    // how many records it has.
    let stands = || {
        let of = |cause| {
            let told = fixture.told_of(cause)?;
            Ok::<_, Box<dyn Error>>((told.last().is_some_and(Option::is_some), told.len()))
        };
        Ok::<_, Box<dyn Error>>([of("rate_limited")?, of("login_missing")?])
    };
    let limited = fixture.folder().join("limited");
    fs::write(&limited, "")?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;
    assert!(matches!(error, AuditError::OutOfMoves { .. }), "{error}");
    let remedy = "sign in the other provider, or wait until a limit is over; \
                  the audit then starts again by itself";
    assert!(error.to_string().ends_with(remedy), "{error}");
    assert_eq!(stands()?, [(true, 1), (false, 0)]);

    fixture.sign_out(CLAUDE_LOGIN)?;
    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;
    assert!(matches!(error, AuditError::LoginMissing { .. }), "{error}");
    assert_eq!(stands()?, [(false, 2), (true, 1)]);

    fs::write(&token, kept)?;
    fs::remove_file(&limited)?;
    let waits = fixture.folder().join("waits");
    fs::write(&waits, "")?;
    let cancel = async {
        let runs = |one: &Value| one["status"] == "RUNNING";
        fixture.wait_for("run.status", "RUN-00000007", runs).await?;
        fixture.cancel("RUN-00000007").await
    };
    let (audited, cancelled) = tokio::join!(fixture.audit(1), cancel);
    cancelled?;
    let error = audited.err().ok_or("the audit decided")?;
    assert!(matches!(error, AuditError::NotDecided(_)), "{error}");
    assert_eq!(stands()?, [(false, 2), (true, 1)]);

    fs::remove_file(&waits)?;
    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;
    assert!(matches!(error, AuditError::Unreadable { .. }), "{error}");
    assert_eq!(stands()?, [(false, 2), (false, 2)]);

    // Each of the seven auditor Runs was one more attempt of the round.
    let keys: Vec<Value> = fixture
        .records("entity.created")?
        .iter()
        .filter(|one| one["request"]["operation"] == "batch.audit")
        .map(|one| one["request"]["idempotency_key"].clone())
        .collect();
    let attempts: Vec<String> = (1..=7)
        .map(|one| format!("audit:{BATCH}:1:{one}"))
        .collect();
    assert_eq!(keys, attempts);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_says_how_to_set_an_api_key_that_is_missing() -> TestResult {
    let fixture = Fixture::of_two("claude", &[], "").await?;
    let config = fixture.root.path().join("config.toml");
    let layer = fs::read_to_string(&config)?;
    let codex = "[accounts.codex]\nauth = ";
    let (plan, key) = (
        format!("{codex}\"subscription\""),
        format!("{codex}\"api_key\""),
    );
    assert!(layer.contains(&plan), "{layer}");
    fs::write(&config, layer.replace(&plan, &key))?;
    fixture.sign_out(CLAUDE_LOGIN)?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(matches!(error, AuditError::LoginMissing { .. }), "{error}");
    let text = error.to_string();
    assert!(text.contains("accounts.codex.auth is api_key"), "{text}");
    let remedy = " where the hub starts and restart the hub, or run \
                  eawf config set --user accounts.codex.auth subscription)";
    assert!(text.contains(remedy), "{text}");
    assert!(!text.contains("dispatch again"), "{text}");
    Ok(())
}

/// The session of the first auditor uses another login than the settings name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_leaves_a_login_that_is_not_the_one_configured() -> TestResult {
    let script = "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
                  exec \"$0\" wrong_auth < /dev/null\nfi";
    let fixture = Fixture::of_two("codex", &[], script).await?;

    on_codex(&fixture).await?;

    let on: Vec<_> = fixture.launched()?.into_iter().map(|one| one.1).collect();
    assert_eq!(on, ["claude", "codex", "codex"]);
    Ok(())
}

/// The auditor is at work when another Run hears that the login is limited for
/// hours, which holds only Runs that have not started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_goes_on_when_its_login_is_limited_while_it_runs() -> TestResult {
    let script = format!(
        "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
         while [ -e limit ]; do sleep 0.02; done\n{}\nfi\n\
         while [ -e hold ]; do sleep 0.02; done",
        limited_until("4102444800")
    );
    let fixture = Fixture::of_two("codex", &[], &script).await?;
    fixture.allow(2)?;
    let (hold, limit) = (
        fixture.folder().join("hold"),
        fixture.folder().join("limit"),
    );
    fs::write(&hold, "")?;
    fs::write(&limit, "")?;
    assert_eq!(fixture.other_work().await?, "RUN-00000003");
    let limits = async {
        let runs = |one: &Value| one["status"] == "RUNNING";
        fixture.wait_for("run.status", "RUN-00000004", runs).await?;
        fs::remove_file(&limit)?;
        fixture.paused().await?;
        // Time for a wrong cancel to come.
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok::<_, Box<dyn Error>>(fs::remove_file(&hold)?)
    };

    let (audited, limited) = tokio::join!(fixture.audit(1), limits);
    limited?;

    let audited = audited?;
    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(audited.audit_run.as_str(), "RUN-00000004");
    Ok(())
}

/// Nobody but Claude is signed in, and its login is limited for hours once the
/// first auditor ran, so the next one stays in the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_waits_for_a_limited_login_when_it_is_the_only_one() -> TestResult {
    let fixture = Fixture::of_two("codex", &[], &limited_until("4102444800")).await?;
    fixture.sign_out(CODEX_LOGIN)?;
    let cancel = async {
        fixture.queued(&["RUN-00000004"]).await?;
        // Time for a wrong cancel to come.
        tokio::time::sleep(Duration::from_millis(300)).await;
        fixture.queued(&["RUN-00000004"]).await?;
        fixture.cancel("RUN-00000004").await
    };

    let (audited, cancelled) = tokio::join!(fixture.audit(1), cancel);
    cancelled?;

    assert!(
        matches!(audited, Err(AuditError::NotDecided(_))),
        "{audited:?}"
    );
    assert_eq!(fixture.auditor_runs()?.len(), 2);
    Ok(())
}

/// The second auditor waits for the end of a limit behind another Run, which
/// starts first then and finds the login expired, while no memory is free
/// for a further Run. Codex, which is signed in meanwhile, takes the audit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_leaves_a_limited_login_it_waits_for_when_that_expires() -> TestResult {
    let script = format!(
        "if [ \"$EAWF_RUN\" = RUN-00000003 ]; then\n\
         while [ -e hold ]; do sleep 0.02; done\n{}\nfi\n\
         while [ -e place ]; do sleep 0.02; done\n\
         exec \"$0\" auth_failure < /dev/null",
        limited_until("'$(($(date +%s) + 3))'")
    );
    let fixture = Fixture::of_two("codex", &[], &script).await?;
    let codex = fixture.root.path().join(CODEX_LOGIN);
    let kept = fs::read(&codex)?;
    fixture.sign_out(CODEX_LOGIN)?;
    let (hold, place) = (
        fixture.folder().join("hold"),
        fixture.folder().join("place"),
    );
    fs::write(&hold, "")?;
    fs::write(&place, "")?;
    let full = fixture.root.path().join("full");
    let expires = async {
        let launched = |_: &Value| true;
        fixture
            .wait_for("run.launch", "RUN-00000003", launched)
            .await?;
        assert_eq!(fixture.other_work().await?, "RUN-00000004");
        fs::remove_file(&hold)?;
        let runs = |one: &Value| one["status"] == "RUNNING";
        fixture.wait_for("run.status", "RUN-00000004", runs).await?;
        fixture.queued(&["RUN-00000005"]).await?;
        fs::write(&full, "")?;
        fs::write(&codex, kept)?;
        fs::remove_file(&place)?;
        let ended = |one: &Value| one["status"] == "CANCELLED";
        fixture
            .wait_for("run.status", "RUN-00000005", ended)
            .await?;
        fs::remove_file(&full)?;
        // One more Run makes the hub look at the queue again.
        fixture.work_on("ABC-0010").await
    };

    let (audited, expired) = tokio::join!(fixture.audit(1), expires);
    expired?;

    assert!(
        matches!(audited, Err(AuditError::Unreadable { .. })),
        "{audited:?}"
    );
    let on: Vec<_> = fixture.launched()?.into_iter().map(|one| one.1).collect();
    assert_eq!(on, ["claude", "codex", "codex"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_ends_with_a_cancel_of_its_auditor() -> TestResult {
    // The worker takes the contract, then ends at the next line, the cancel.
    let script = "read -r contract; read -r cancel; exit 3";
    let fixture = Fixture::of_two("codex", &[], script).await?;
    let cancel = async {
        let runs = |one: &Value| one["status"] == "RUNNING";
        fixture.wait_for("run.status", "RUN-00000003", runs).await?;
        fixture.cancel("RUN-00000003").await
    };

    let (audited, cancelled) = tokio::join!(fixture.audit(1), cancel);
    cancelled?;

    assert!(
        matches!(audited, Err(AuditError::NotDecided(_))),
        "{audited:?}"
    );
    let ended = |one: &Value| one["status"] == "CANCELLED";
    fixture
        .wait_for("run.status", "RUN-00000003", ended)
        .await?;
    assert_eq!(fixture.auditor_runs()?.len(), 1);
    assert!(fixture.records("notice")?.is_empty());
    assert!(fixture.audited()?.is_empty());
    fixture.assert_untouched()
}

/// The gate makes the file that its output goes to one that nobody may read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_ends_its_run_when_the_output_of_a_gate_is_gone() -> TestResult {
    let gate = "cd ../../local && mkdir -p evidence/RUN-00000003/ABC-0001 &&\n\
                umask 0555 && : > evidence/RUN-00000003/ABC-0001/G-01.partial; exit 1";
    let fixture = Fixture::with(&[("G-01", gate)], "claude", CLAUDE, |_| ()).await?;
    fixture.says(1, &summary(&ALL, json!([])))?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(matches!(error, AuditError::Internal(_)), "{error}");
    let errors = fixture.records("run.error")?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["code"], "gates_not_run");
    let last = fixture.records("run.status")?;
    let last = last.last().ok_or("the Run did not end")?;
    assert_eq!(last["run"], "RUN-00000003");
    assert_eq!(last["status"], "CANCELLED");
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_passes_after_a_restart_ended_the_auditors_it_left() -> TestResult {
    let fixture = Fixture::new().await?;
    let digest = format!("sha256:{}", "0".repeat(64));
    for (number, status) in [(3, "QUEUED"), (4, "RUNNING")] {
        let key = format!("audit:{BATCH}:1:{}", number - 2);
        let created = json!({
            "request": {"operation": "batch.audit", "digest": digest, "idempotency_key": key},
            "entity": {"kind": "run", "row": {
                "key": format!("RUN-{number:08}"), "task_key": "ABC-0002", "job_key": null,
                "status": status, "exit_class": null, "salvaged": false, "retry_of": null,
                "interrupted_cause": null, "worktree_disposition": null,
            }},
        });
        fixture.write("entity.created", created).await?;
    }
    let fixture = fixture.restart().await?;

    eawf_hub::recovery::recover(&fixture.hub, &fixture.state).await?;

    for (run, status) in [("RUN-00000003", "CANCELLED"), ("RUN-00000004", "FAILED")] {
        let ended = |one: &Value| one["status"] == status;
        fixture.wait_for("run.status", run, ended).await?;
    }
    assert!(fixture.records("task.status")?.is_empty());
    fixture.says(1, &summary(&ALL, json!([])))?;
    let audited = fixture.audit(1).await?;
    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(audited.audit_run.as_str(), "RUN-00000005");
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_refuses_a_batch_without_tasks_or_with_one_not_landed() -> TestResult {
    let fixture = Fixture::new().await?;
    let empty = "BAT-0002".parse()?;
    let refused = audit(
        &fixture.hub,
        &fixture.state,
        &empty,
        NonZeroU32::MIN,
        &fixture.head,
    )
    .await;
    assert!(matches!(refused, Err(AuditError::NoTask(_))), "{refused:?}");

    fixture
        .write(
            "batch.step",
            json!({
                "batch": BATCH, "task": "ABC-0001", "run": "RUN-00000001", "step": "dispatched",
                "ref": {"provider_session": "s"}, "at": "2026-01-01T00:00:09.000Z",
            }),
        )
        .await?;
    let refused = fixture.audit(1).await;
    assert!(
        matches!(&refused, Err(AuditError::NotLanded { task, .. }) if task.as_str() == "ABC-0001"),
        "{refused:?}"
    );
    assert!(fixture.auditor_runs()?.is_empty());
    fixture.assert_untouched()
}

/// A user layer that lets one Run work at a time.
fn one_run() -> String {
    format!("{CLAUDE}[hub]\nmax_runs = 1\n")
}

impl Fixture {
    /// Calls `method` of the hub from the main checkout.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main);
        let hub = Arc::clone(&self.hub);
        let answer = self.hub.dispatch.call(method, Call { hub, params });
        let answer = answer.await?;
        if answer
            .get("errors")
            .is_some_and(|errors| errors != &json!([]))
        {
            return Err(format!("{method} was refused: {answer}").into());
        }
        Ok(answer)
    }

    /// Dispatches a Task of its own beside the Batch and returns its Run.
    async fn other_work(&self) -> Result<String, Box<dyn Error>> {
        self.work_on("ABC-0009").await
    }

    /// Dispatches the new Task `key` and returns its Run.
    async fn work_on(&self, key: &str) -> Result<String, Box<dyn Error>> {
        self.call(
            "domain.task.create",
            json!({
                "urn": format!("eawf://ABC/task/{key}"), "expected_revision": 0,
                "idempotency_key": format!("create {key}"), "actor": "operator:OP-0001",
                "spec": {"key": key, "title": "Do the work", "intent": "The work."},
            }),
        )
        .await?;
        let answer = self
            .call(
                "runtime.task.dispatch",
                json!({"task": key, "idempotency_key": format!("start {key}")}),
            )
            .await?;
        Ok(answer["run"].as_str().ok_or("no Run")?.to_owned())
    }

    /// Waits for a record of `kind` about `run` that `select` accepts.
    async fn wait_for(&self, kind: &str, run: &str, select: impl Fn(&Value) -> bool) -> TestResult {
        until(&format!("the {kind} of {run}"), async || {
            let records = self.records(kind)?;
            Ok(records.iter().any(|one| one["run"] == run && select(one)))
        })
        .await
    }

    /// Waits until the Runs that wait for admission are `runs`.
    async fn queued(&self, runs: &[&str]) -> TestResult {
        until(&format!("the queue of {runs:?}"), async || {
            let queue = self.call("runtime.dispatch.queue.read", json!({})).await?;
            let listed = queue["runs"].as_array().ok_or("no list")?;
            let waiting: Vec<&str> = listed
                .iter()
                .filter(|run| run["status"] == "QUEUED")
                .filter_map(|run| run["run"].as_str())
                .collect();
            Ok(waiting == runs)
        })
        .await
    }
}

/// Lets one Run work at a time and asks for the audit and for another one,
/// the audit first when `audit_first`.
async fn take_turns(audit_first: bool) -> TestResult {
    let fixture = Fixture::with(&[("G-01", "true")], "claude", &one_run(), |_| ()).await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    fixture.says(2, &summary(&ALL, json!([])))?;
    let hold = fixture.folder().join("hold");
    fs::write(&hold, "")?;
    let work = async {
        if audit_first {
            fixture
                .wait_for("run.launch", "RUN-00000003", |_| true)
                .await?;
        }
        fixture.other_work().await
    };
    let audit = async {
        if !audit_first {
            fixture
                .wait_for("run.launch", "RUN-00000003", |_| true)
                .await?;
        }
        Ok::<_, Box<dyn Error>>(fixture.audit(1).await?)
    };
    let second = async {
        fixture.queued(&["RUN-00000004"]).await?;
        Ok::<_, Box<dyn Error>>(fs::remove_file(&hold)?)
    };

    let (worked, audited, ()) = tokio::try_join!(work, audit, second)?;

    assert_eq!(audited.verdict, Verdict::Pass);
    let ended = |one: &Value| one["status"] == "COMPLETED";
    fixture.wait_for("run.status", &worked, ended).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_waits_for_a_task_when_one_run_may_work() -> TestResult {
    take_turns(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_holds_a_task_back_when_one_run_may_work() -> TestResult {
    take_turns(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_starts_no_auditor_once_its_batch_or_milestone_moved_on() -> TestResult {
    for (kind, key, to) in [
        ("batch", BATCH, "FAILED"),
        ("milestone", "MLS-0001", "CANCELLED"),
    ] {
        let fixture = Fixture::with(&[("G-01", "true")], "claude", &one_run(), |_| ()).await?;
        let hold = fixture.folder().join("hold");
        fs::write(&hold, "")?;
        fixture.says(1, &summary(&ALL, json!([])))?;
        fixture.says(2, &summary(&ALL, json!([])))?;
        fixture.other_work().await?;
        let moves = async {
            fixture.queued(&["RUN-00000004"]).await?;
            let digest = format!("sha256:{}", "0".repeat(64));
            fixture
                .write(
                    "entity.status",
                    json!({
                        "request": {"operation": "o", "idempotency_key": "m", "digest": digest},
                        "entity": {"kind": kind, "move": {"key": key, "from": "ACTIVE", "to": to}},
                    }),
                )
                .await?;
            Ok::<_, Box<dyn Error>>(fs::remove_file(&hold)?)
        };

        let (audited, moved) = tokio::join!(fixture.audit(1), moves);
        moved?;

        assert!(
            matches!(audited, Err(AuditError::NotDecided(_))),
            "{kind}: {audited:?}"
        );
        let errors = fixture.records("run.error")?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["code"], "audit_moved_on", "{errors:?}");
        let launches = fixture.records("run.launch")?;
        assert!(launches.iter().all(|one| one["run"] != "RUN-00000004"));
        let again = fixture.audit(1).await;
        assert!(matches!(again, Err(AuditError::NotActive(_))), "{again:?}");
        assert_eq!(fixture.auditor_runs()?.len(), 1);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_fails_where_the_auditor_passes_what_is_not_proved() -> TestResult {
    let fixture = Fixture::with(
        &[("G-01", "echo the part that broke; exit 1")],
        "claude",
        CLAUDE,
        |_| (),
    )
    .await?;
    // The gate of c1 failed, and c2 is left out.
    let said = summary(&[("ABC-0001", "c1"), ("ABC-0002", "c1")], json!([]));
    fixture.says(1, &said)?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Fail);
    let failed = serde_json::to_value(&audited.failed)?;
    assert_eq!(failed, json!([{"task": "ABC-0001", "gate": "G-01"}]));
    let about: Vec<Option<String>> = fixture
        .findings()?
        .iter()
        .map(|one| one.finding.criterion_id.as_ref().map(ToString::to_string))
        .collect();
    assert_eq!(about, [Some("c1".to_owned()), Some("c2".to_owned())]);
    let told = fixture.told(1)?;
    let prompt = told["prompt"].as_str().ok_or("no prompt")?;
    assert!(prompt.contains("\"G-01\": failed"), "{prompt}");
    assert!(prompt.contains("\n> the part that broke\n"), "{prompt}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_that_cannot_be_read_starts_one_more_run() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut unknown = summary(&ALL, json!([]));
    unknown["verdict"] = json!("pass");
    fixture.says(1, &unknown)?;
    fixture.says(2, &summary(&ALL, json!([])))?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(audited.audit_run.as_str(), "RUN-00000004");
    assert_eq!(fixture.auditor_runs()?.len(), 2);
    // The gates ran once, for both.
    let second = fixture.told(2)?["prompt"].to_string();
    assert!(
        second.contains("RUN-00000003/ABC-0001/G-01.txt"),
        "{second}"
    );
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_is_audit_unreadable_after_a_crash_and_an_unknown_task() -> TestResult {
    let fixture = Fixture::new().await?;
    // The first Run finds no summary and crashes.
    fixture.says(2, &summary(&[("ABC-0009", "c1")], json!([])))?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(matches!(error, AuditError::Unreadable { .. }), "{error}");
    let text = error.to_string();
    assert!(text.starts_with("audit_unreadable: "), "{text}");
    assert!(text.contains("ABC-0009"), "{text}");
    assert_eq!(fixture.auditor_runs()?.len(), 2);
    assert!(fixture.audited()?.is_empty());
    assert!(fixture.findings()?.is_empty());
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_comes_from_one_more_run_after_a_worker_that_said_nothing() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    fs::write(fixture.folder().join("mute"), "")?;

    let audited = fixture.audit(1).await?;

    assert_eq!(audited.verdict, Verdict::Pass);
    assert_eq!(fixture.auditor_runs()?.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_is_none_when_the_audited_tree_was_changed() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    fs::write(fixture.folder().join("meddle"), "")?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(
        matches!(error, AuditError::Worktree(WorktreeError::Changed { .. })),
        "{error}"
    );
    assert!(fixture.audited()?.is_empty());
    let left = fixture.repo.worktree("audit-bat-0001").join("src/a");
    assert_eq!(fs::read_to_string(left)?, "changed\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_of_one_round_and_head_adds_nothing() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut findings = defect("minor");
    let major = defect("major")[0].clone();
    findings.as_array_mut().ok_or("no list")?.push(major);
    fixture.says(1, &summary(&ALL, findings))?;

    // Two at once, then one more.
    let (first, second) = tokio::join!(fixture.audit(1), fixture.audit(1));
    let (first, second) = (first?, second?);
    let third = fixture.audit(1).await?;

    assert_eq!(first, second);
    assert_eq!(first, third);
    assert_eq!(fixture.auditor_runs()?.len(), 1);
    assert_eq!(fixture.audited()?.len(), 1);
    assert_eq!(fixture.records("finding.recorded")?.len(), 2);
    assert_eq!(fixture.created("batch.audit.backlog")?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_after_a_hub_restart_reads_the_last_disposition() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, defect("major")))?;
    let audited = fixture.audit(1).await?;
    let mut fixed = fixture.findings()?.pop().ok_or("no finding")?;
    fixed.finding.disposition = FindingDisposition::Fixed;
    fixture
        .record(Body::FindingRecorded(Box::new(fixed.clone())))
        .await?;

    let fixture = fixture.restart().await?;

    assert_eq!(fixture.findings()?, [fixed]);
    assert_eq!(fixture.audit(1).await?, audited);
    assert_eq!(fixture.auditor_runs()?.len(), 1);
    assert_eq!(fixture.records("finding.recorded")?.len(), 2);
    Ok(())
}

impl Fixture {
    /// Ends the hub and starts another over the same files.
    async fn restart(self) -> Result<Self, Box<dyn Error>> {
        let Self {
            root,
            main,
            repo,
            hub: old,
            state,
            base,
            head,
        } = self;
        // A drain waits for whoever still holds the repository.
        drop(state);
        old.repos.drain().await;
        let folder = fs::canonicalize(root.path())?;
        let (hub, state) = hub(&folder, &main, CLAUDE, |_| ()).await?;
        Ok(Self {
            root,
            main,
            repo,
            hub,
            state,
            base,
            head,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_in_a_later_round_holds_the_batch_until_the_finding_is_closed() -> TestResult {
    let mut fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, defect("major")))?;
    fixture.audit(1).await?;
    fs::write(fixture.main.join("src/fixed"), "fixed\n")?;
    git(&fixture.main, &["add", "src/fixed"])?;
    git(&fixture.main, &["commit", "--quiet", "-m", "the fix"])?;
    fixture.head = ObjectId::try_from(git(&fixture.main, &["rev-parse", "HEAD"])?)?;
    fixture.says(2, &summary(&ALL, json!([])))?;
    fixture.says(3, &summary(&ALL, json!([])))?;

    let held = fixture.audit(2).await?;

    assert_eq!(held.verdict, Verdict::Fail);
    let prompt = fixture.told(2)?["prompt"].to_string();
    assert!(
        prompt.contains("R1-01, major, defect, ABC-0002"),
        "{prompt}"
    );
    let since = prompt
        .split("since the last audit")
        .nth(1)
        .ok_or("no list")?;
    let list = since.split("## Report").next().ok_or("no list")?;
    assert!(
        list.contains("src/fixed") && !list.contains("src/b"),
        "{list}"
    );

    let mut fixed = fixture.findings()?.pop().ok_or("no finding")?;
    fixed.finding.disposition = FindingDisposition::Fixed;
    fixture
        .record(Body::FindingRecorded(Box::new(fixed)))
        .await?;
    assert_eq!(fixture.audit(3).await?.verdict, Verdict::Pass);
    Ok(())
}

/// Of three findings one is fixed, one put off and one answered as no defect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_shows_a_fixed_finding_until_an_audit_passes() -> TestResult {
    let fixture = Fixture::new().await?;
    let found: Vec<Value> = ["one", "two", "three"]
        .iter()
        .map(|text| {
            let mut found = defect("major")[0].take();
            found["evidence"] = json!(text);
            found
        })
        .collect();
    fixture.says(1, &summary(&ALL, json!(found)))?;
    fixture.audit(1).await?;
    for (mut one, disposition) in fixture.findings()?.into_iter().zip([
        FindingDisposition::Fixed,
        FindingDisposition::Deferred,
        FindingDisposition::Rebutted,
    ]) {
        one.finding.disposition = disposition;
        fixture.record(Body::FindingRecorded(Box::new(one))).await?;
    }

    for round in [2, 3] {
        fixture.says(round, &summary(&ALL, json!([])))?;
        assert_eq!(fixture.audit(round).await?.verdict, Verdict::Pass);
        let prompt = fixture.told(round)?["prompt"].to_string();
        assert_eq!(prompt.contains("- R1-01, major"), round == 2, "{prompt}");
        assert!(!prompt.contains("R1-02"), "{prompt}");
        assert!(!prompt.contains("R1-03"), "{prompt}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_rebuts_what_an_audit_left_that_recorded_no_step() -> TestResult {
    let fixture = Fixture::new().await?;
    let left = json!({
        "scope_ref": format!("eawf://ABC/batch/{BATCH}"), "task": "ABC-0001",
        "finding": {
            "id": "R1-02", "lens": "audit", "criterion_id": null, "rule_id": null,
            "kind": "defect", "severity": "major", "paths": [], "evidence": "src/a:1",
            "disposition": "open", "fix_commit_tree": null,
        },
    });
    fixture
        .record(Body::FindingRecorded(serde_json::from_value(left)?))
        .await?;
    fixture.says(1, &summary(&ALL, json!([])))?;

    assert_eq!(fixture.audit(1).await?.verdict, Verdict::Pass);

    let dispositions: Vec<_> = fixture
        .findings()?
        .iter()
        .map(|one| one.finding.disposition)
        .collect();
    assert_eq!(dispositions, [FindingDisposition::Rebutted]);
    Ok(())
}

/// Each gate passes only with the folder of the provider that ran its Task, and
/// the auditor runs on one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_runs_each_gate_with_the_tools_its_task_was_proved_with() -> TestResult {
    // The gate of the last one takes away the login of the first auditor, which
    // then moves to the other provider.
    for (provider, layer, gate, auditors) in [
        ("codex", CLAUDE, "codex-tool && ! claude-tool", 1),
        ("claude", CLAUDE, "claude-tool && ! codex-tool", 1),
        (
            "claude",
            &*both(),
            "claude-tool && ! codex-tool && rm ../../../../operator/.codex/auth.json",
            2,
        ),
    ] {
        let fixture = Fixture::with(&[("G-01", gate)], provider, layer, |workers| {
            if auditors == 2 {
                let codex = workers.operator_home.join(".codex");
                fs::create_dir_all(&codex).unwrap();
                fs::write(codex.join("auth.json"), "{\"tokens\": {}}").unwrap();
            }
            let root = workers.operator_home.with_file_name("tools");
            for (name, program) in [("claude", "node"), ("codex", "codex")] {
                let folder = root.join(name);
                fs::create_dir_all(&folder).unwrap();
                let tool = folder.join(format!("{name}-tool"));
                fs::write(&tool, "#!/bin/sh\n").unwrap();
                let shell = folder.join(program);
                fs::write(&shell, "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
                for file in [tool, shell] {
                    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
                    fs::set_permissions(file, mode).unwrap();
                }
            }
            workers.claude_sdk.node = root.join("claude/node");
            let path = format!("{}:/usr/bin:/bin", root.join("codex").display());
            workers.env.insert("PATH".into(), path.into());
        })
        .await?;
        fixture.says(1, &summary(&ALL, json!([])))?;

        let audited = fixture.audit(1).await?;

        assert_eq!(audited.failed, [], "the work was on {provider}");
        assert_eq!(fixture.auditor_runs()?.len(), auditors);
        assert_eq!(fixture.launched()?.last().ok_or("no launch")?.1, "claude");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_is_told_every_open_finding_however_much_they_say() -> TestResult {
    let fixture = Fixture::new().await?;
    let major = defect("major")[0].clone();
    let findings: Vec<Value> = (0..40)
        .map(|number| {
            let mut finding = major.clone();
            finding["evidence"] = json!(format!("{number}: {}", "x".repeat(2000)));
            finding
        })
        .collect();
    fixture.says(1, &summary(&ALL, json!(findings)))?;
    fixture.says(2, &summary(&ALL, json!([])))?;
    fixture.audit(1).await?;

    assert_eq!(fixture.audit(2).await?.verdict, Verdict::Fail);

    let told = fixture.told(2)?;
    let prompt = told["prompt"].as_str().ok_or("no prompt")?;
    assert_eq!(prompt.matches("\n- R1-").count(), 40);
    Ok(())
}

/// The plan has the next key for a Task of its own, and applying it would
/// take the DRAFT for that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_puts_no_defect_off_under_a_key_an_open_plan_has() -> TestResult {
    let fixture = Fixture::new().await?;
    for (plan, status, task) in [
        ("PRV-0002", "VALIDATED", "ABC-0004"),
        ("PRV-0003", "SUPERSEDED", "ABC-0008"),
    ] {
        fixture
            .record(Body::PlanSubmitted(serde_json::from_value(json!({
                "request": {
                    "operation": "submit", "idempotency_key": plan,
                    "digest": format!("sha256:{}", "0".repeat(64)),
                },
                "status": status,
                "proposal": {
                    "key": plan, "parent_key": null,
                    "author": {"principal_kind": "service", "principal_id": "ABC-PLANNER"},
                    "body": {
                        "milestone_urn": "eawf://ABC/milestone/MLS-0001",
                        "milestone": {
                            "key": "MLS-0001", "primary_track_ref": "eawf://ABC/track/TRK-CORE",
                            "title": "m", "description": "", "outcome": "o", "appetite": "S",
                            "target_date": null, "exclusions": [], "acceptance_journey": [],
                        },
                        "batches": [], "dropped_tasks": [],
                        "tasks": [{
                            "urn": format!("eawf://ABC/task/{task}"),
                            "batch_ref": format!("eawf://ABC/batch/{BATCH}"),
                            "priority": "P1", "intent": "i", "criteria": [],
                            "run_purpose": null,
                        }],
                    },
                },
            }))?))
            .await?;
    }
    fixture.says(1, &summary(&ALL, defect("minor")))?;

    fixture.audit(1).await?;

    let tasks = fixture.created("batch.audit.backlog")?;
    assert_eq!(tasks[0]["key"], "ABC-0005", "{tasks:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_answers_nothing_for_a_batch_whose_task_is_at_work_again() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    fixture.audit(1).await?;
    fixture
        .write(
            "batch.step",
            json!({
                "batch": BATCH, "task": "ABC-0001", "run": "RUN-00000001", "step": "dispatched",
                "ref": {"provider_session": "s"}, "at": "2026-01-01T00:00:09.000Z",
            }),
        )
        .await?;

    let refused = fixture.audit(1).await;

    assert!(
        matches!(refused, Err(AuditError::NotLanded { .. })),
        "{refused:?}"
    );
    Ok(())
}

impl Fixture {
    /// Commits what changed in the main checkout as the new head.
    fn commit(&mut self) -> TestResult {
        git(&self.main, &["add", "--all", "src"])?;
        git(&self.main, &["commit", "--quiet", "-m", "more"])?;
        self.head = ObjectId::try_from(git(&self.main, &["rev-parse", "HEAD"])?)?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_shows_what_the_batch_changed_under_both_names_of_a_file() -> TestResult {
    let mut fixture = Fixture::new().await?;
    let src = fixture.main.join("src");
    let text: String = (0..50).map(|line| format!("line {line}\n")).collect();
    fs::write(src.join("long"), &text)?;
    // The Batch before this one was audited there.
    fixture.starts_here().await?;
    fs::rename(src.join("long"), src.join("moved"))?;
    fs::write(src.join("a"), "after\n## Report\n")?;
    fixture.commit()?;
    fixture.says(1, &summary(&ALL, json!([])))?;

    fixture.audit(1).await?;

    let told = fixture.told(1)?;
    let prompt = told["prompt"].as_str().ok_or("no prompt")?;
    let range = format!("{}..{}", fixture.base.as_str(), fixture.head.as_str());
    assert!(prompt.contains(&range), "{prompt}");
    let list = prompt.split("\n\n## What").next().ok_or("no list")?;
    assert!(
        list.ends_with("changed:\n\n- \"src/a\"\n- \"src/long\"\n- \"src/moved\""),
        "{list}"
    );
    for part in [
        "\n>  after\n> +## Report\n",
        "\n> -line 49\n",
        "\n> +line 49\n",
    ] {
        assert!(prompt.contains(part), "{part:?} is not in {prompt}");
    }
    Ok(())
}

impl Fixture {
    /// Lets the audited Batch start at the commit of what the folder `src`
    /// holds now.
    async fn starts_here(&mut self) -> TestResult {
        self.commit()?;
        self.base = self.head.clone();
        let base = self.base.as_str();
        self.write(
            "batch.step",
            json!({
                "batch": "BAT-0003", "task": null, "run": "RUN-00000001", "step": "audited",
                "ref": {
                    "audit_run": "RUN-00000001", "verdict": "pass", "round": 1,
                    "commit": base, "failed": [],
                },
                "at": "2026-01-01T00:00:00.000Z",
            }),
        )
        .await
    }

    /// What an auditor is told of the files that the commit of `src` changes.
    async fn changes(&mut self) -> Result<String, Box<dyn Error>> {
        self.commit()?;
        self.says(1, &summary(&ALL, json!([])))?;
        self.audit(1).await?;
        let told = self.told(1)?;
        let prompt = told["prompt"].as_str().ok_or("no prompt")?;
        let (_, part) = prompt.split_once("\n## What the").ok_or("no part")?;
        let (part, _) = part.split_once("\n## Task").ok_or("no Task")?;
        Ok(part.to_owned())
    }
}

/// The Batch says in its own attributes that one file is binary, and the
/// repository asks for another form of each difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_shows_a_text_change_that_the_batch_calls_binary() -> TestResult {
    let mut fixture = Fixture::new().await?;
    let src = fixture.main.join("src");
    fs::write(src.join("hidden"), "one\ntwo\nthree\n")?;
    fs::write(src.join("image"), b"\0\x01")?;
    fs::write(src.join("old-image"), b"\0\x01")?;
    fs::write(src.join("swap"), "was a file\n")?;
    fixture.starts_here().await?;
    for (key, value) in [("diff.noprefix", "true"), ("diff.context", "0")] {
        git(&fixture.main, &["config", key, value])?;
    }
    fs::write(src.join(".gitattributes"), "hidden -diff\n")?;
    fs::write(src.join("hidden"), "one\ntwo\nTHREE\n")?;
    fs::write(src.join("image"), b"\0\x02")?;
    fs::remove_file(src.join("old-image"))?;
    fs::remove_file(src.join("swap"))?;
    fs::create_dir(src.join("swap"))?;
    fs::write(src.join("swap/in"), "inside\n")?;
    fs::write(src.join("*"), "star\n")?;

    let part = fixture.changes().await?;

    assert!(
        part.contains("\n>  one\n>  two\n> -three\n> +THREE\n"),
        "{part}"
    );
    assert!(
        part.contains("\n> --- a/src/hidden\n> +++ b/src/hidden\n"),
        "{part}"
    );
    assert!(!part.contains("Binary files"), "{part}");
    for once in ["> +THREE\n", "> +star\n", "> -was a file\n", "> +inside\n"] {
        assert_eq!(part.matches(once).count(), 1, "{once}: {part}");
    }
    let named = "so read the files: \"src/image\", \"src/old-image\" (deleted).\n";
    assert!(part.contains(named), "{part}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_shows_to_which_commit_a_submodule_moved() -> TestResult {
    let mut fixture = Fixture::new().await?;
    let sub = fixture.main.join("src/sub");
    fs::create_dir(&sub)?;
    git(&sub, &["init", "--quiet"])?;
    let hooks = sub.join(".git/hooks");
    for (name, value) in [
        ("user.name", "eawf fixture"),
        ("user.email", ""),
        ("maintenance.auto", "false"),
        ("core.hooksPath", &*hooks.to_string_lossy()),
    ] {
        git(&sub, &["config", name, value])?;
    }
    let next = |text: &str| {
        git(&sub, &["commit", "--quiet", "--allow-empty", "-m", text])?;
        git(&sub, &["rev-parse", "HEAD"])
    };
    let old = next("old")?;
    fixture.starts_here().await?;
    let new = next("new")?;

    let part = fixture.changes().await?;

    let moved = format!("\n> -Subproject commit {old}\n> +Subproject commit {new}\n");
    assert!(part.contains(&moved), "{part}");
    assert!(!part.contains("read the files"), "{part}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_says_how_long_a_cut_difference_is_and_that_its_file_is_gone() -> TestResult {
    let mut fixture = Fixture::new().await?;
    let long = fixture.main.join("src/long");
    fs::write(&long, "line\n".repeat(20_000))?;
    fixture.starts_here().await?;
    fs::remove_file(&long)?;

    let part = fixture.changes().await?;

    let range = [fixture.base.as_str(), fixture.head.as_str()];
    let printed = git(
        &fixture.main,
        &["diff", range[0], range[1], "--", "src/long"],
    )?;
    // The helper takes the last line break away.
    let bytes = printed.len() + 1;
    assert!(bytes > 120_000, "{bytes}");
    assert!(part.contains(&format!(" of {bytes} bytes:\n")), "{bytes}");
    assert!(
        part.ends_with(
            "so read the files: \"src/long\" (deleted).\nA file marked as deleted is not in your working folder.\n"
        ),
        "{}",
        &part[part.ceil_char_boundary(part.len().saturating_sub(300))..]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_names_the_files_past_those_it_shows() -> TestResult {
    let mut fixture = Fixture::new().await?;
    fs::write(fixture.main.join("src/a"), "of the Batch before\n")?;
    fixture.starts_here().await?;
    for number in 0..202 {
        fs::write(fixture.main.join(format!("src/n{number:03}")), "x\n")?;
    }

    let part = fixture.changes().await?;

    assert_eq!(part.matches("> diff --git").count(), 200);
    let named = "so read the files: \"src/n200\", \"src/n201\".\n";
    assert!(part.ends_with(named), "{part}");
    Ok(())
}

/// The Task that landed last binds the auditor, and its provider decides
/// where as many Tasks ran on each one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_works_for_the_task_that_landed_last() -> TestResult {
    for (last, provider) in [("ABC-0002", "claude"), ("ABC-0001", "codex")] {
        let fixture = Fixture::of_two("claude", &[], "").await?;
        fixture.launch("RUN-00000002", "codex").await?;
        if last == "ABC-0001" {
            fixture.landed(1, &fixture.head, 9).await?;
        }

        // The scripted auditor cannot report for Codex.
        let _ = fixture.audit(1).await;

        let runs = fixture.auditor_runs()?;
        assert_eq!(runs[0]["task_key"], last, "{runs:?}");
        assert_eq!(fixture.launched()?[0].1, provider);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_counts_no_auditor_run_as_work_of_a_task() -> TestResult {
    let fixture = Fixture::of_two("codex", &[], "").await?;
    fixture.audit(1).await?;
    fixture.audit(2).await?;

    let both = [("RUN-00000003", "claude"), ("RUN-00000004", "claude")];
    assert_eq!(fixture.launched()?, runs(&both));
    let opened = fixture.records("run.open")?;
    assert_eq!(opened.len(), 2, "{opened:?}");
    for run in opened {
        assert_eq!(run["parent_run"], "RUN-00000002", "{run}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_repeat_takes_round_ten_for_no_part_of_round_one() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, defect("major")))?;
    fixture.audit(1).await?;
    let mut later = fixture.findings()?.pop().ok_or("no finding")?;
    later.finding.disposition = FindingDisposition::Fixed;
    fixture
        .record(Body::FindingRecorded(Box::new(later.clone())))
        .await?;
    later.finding.id = "R10-01".parse()?;
    later.finding.disposition = FindingDisposition::Open;
    fixture
        .record(Body::FindingRecorded(Box::new(later)))
        .await?;
    let mut fixture = fixture;
    fs::write(fixture.main.join("src/b"), "newer\n")?;
    fixture.commit()?;
    fixture.says(2, &summary(&ALL, json!([])))?;

    assert_eq!(fixture.audit(1).await?.verdict, Verdict::Fail);

    let left = fixture.findings()?;
    let left = left.iter().find(|one| one.finding.id.as_str() == "R10-01");
    let left = left.ok_or("the finding is gone")?;
    assert_eq!(left.finding.disposition, FindingDisposition::Open);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_ends_with_a_cancel_of_its_run_while_a_gate_runs() -> TestResult {
    let gate = [("G-01", "touch ../begun; exec sleep 600")];
    let fixture = Fixture::with(&gate, "claude", CLAUDE, |_| ()).await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    let begun = fixture.repo.worktree("begun");
    let cancel = async {
        until("the gate", async || Ok(begun.exists())).await?;
        fixture.cancel("RUN-00000003").await
    };

    let (audited, cancelled) = tokio::join!(fixture.audit(1), cancel);
    cancelled?;

    let error = audited.err().ok_or("the audit decided")?;
    assert!(
        matches!(
            &error,
            AuditError::Gates {
                error: GateError::Cancelled { .. },
                ..
            }
        ),
        "{error}"
    );
    let ended = |one: &Value| one["status"] == "CANCELLED";
    fixture
        .wait_for("run.status", "RUN-00000003", ended)
        .await?;
    assert_eq!(fixture.auditor_runs()?.len(), 1);
    assert!(fixture.launched()?.is_empty());
    assert!(fixture.audited()?.is_empty());
    assert!(fixture.records("notice")?.is_empty());
    fixture.assert_untouched()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_is_none_with_a_notice_when_a_gate_has_no_result() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    let evidence = fixture.repo.local(LocalKind::Evidence)?;
    if evidence.exists() {
        fs::remove_dir_all(&evidence)?;
    }
    fs::write(&evidence, "")?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(matches!(error, AuditError::Gates { .. }), "{error}");
    let notices = fixture.records("notice")?;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["key"], "gates_not_run:eawf://ABC/task/ABC-0001");
    let errors = fixture.records("run.error")?;
    assert_eq!(errors[0]["code"], "gates_not_run", "{errors:?}");
    assert!(fixture.launched()?.is_empty());
    fixture.assert_untouched()
}

/// The first auditor leads git elsewhere, so the second has no worktree it
/// could trust.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_audit_starts_no_auditor_in_a_worktree_that_leads_elsewhere() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &json!("no form"))?;
    fixture.says(2, &summary(&ALL, json!([])))?;
    fs::write(fixture.folder().join("redirect"), "")?;

    let error = fixture.audit(1).await.err().ok_or("the audit decided")?;

    assert!(
        matches!(
            error,
            AuditError::Worktree(WorktreeError::Redirected { .. })
        ),
        "{error}"
    );
    assert!(!fixture.folder().join("told-2").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_verdict_is_not_read_from_a_report_that_says_blocked() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    fixture.says(2, &summary(&ALL, json!([])))?;
    fs::write(fixture.folder().join("blocked"), "")?;

    let audited = fixture.audit(1).await?;

    let reports = fixture.records("run.report")?;
    assert!(
        reports
            .iter()
            .any(|one| one["run"] == "RUN-00000003" && one["report"]["verdict"] == "blocked"),
        "{reports:?}"
    );
    assert_eq!(audited.audit_run.as_str(), "RUN-00000004");
    Ok(())
}

/// A refused host is the one thing of a gate that names its activity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_audit_runs_a_gate_under_the_activity_of_its_task() -> TestResult {
    use std::io::{Read as _, Write as _};

    let gate = [(
        "G-01",
        "touch ../begun; while [ -e ../begun ]; do sleep 0.02; done",
    )];
    let fixture = Fixture::with(&gate, "claude", CLAUDE, |_| ()).await?;
    fixture.says(1, &summary(&ALL, json!([])))?;
    let begun = fixture.repo.worktree("begun");
    let home = fixture.hub.workers.runs.join("ABC-RUN-00000003");
    let refused = async {
        until("the gate", async || Ok(begun.exists())).await?;
        let mut proxy = std::os::unix::net::UnixStream::connect(home.join("gate-proxy.sock"))?;
        proxy.write_all(
            b"CONNECT nowhere.example:443 HTTP/1.1\r\nHost: nowhere.example:443\r\n\r\n",
        )?;
        let mut answer = [0; 12];
        tokio::task::spawn_blocking(move || proxy.read_exact(&mut answer).map(|()| answer))
            .await??;
        Ok::<_, Box<dyn Error>>(fs::remove_file(&begun)?)
    };

    let (audited, refused) = tokio::join!(fixture.audit(1), refused);
    refused?;
    audited?;

    let decided = fixture.records("sandbox_decision")?;
    assert_eq!(decided.len(), 1, "{decided:?}");
    assert_eq!(decided[0]["decision"], "deny", "{decided:?}");
    assert_eq!(decided[0]["activity"], "implement", "{decided:?}");
    Ok(())
}
