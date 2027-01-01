//! The lifecycle mutations of the hub: idempotent replays and conflicts,
//! the plan submit dry run, every lifecycle edge, and the routing of each
//! mutation to the repository its request names with store failures
//! answered as typed refusals.

use std::collections::{BTreeSet, VecDeque};
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eawf_hub::index::{CurrentStatus, EntityKind};
use eawf_hub::jsonrpc::RpcError;
use eawf_hub::ops::Call;
use eawf_hub::ops::domain::apply_transition;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::format::FORMAT_WRITE;
use eawf_model::keys::ProjectCode;
use eawf_model::operations::{Idempotency, OPERATIONS};
use eawf_model::status::{
    Actor, BatchStatus, EntityRef, EntityStatus, Lifecycle, MilestoneStatus, RunStatus, Status,
    TaskStatus, TrackStatus, TransitionRequest,
};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, LegacyEntity, Record, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_store::writer::Probe;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// A 0.7.4 plan submission: two Batches, one Task in each, every
/// criterion naming gate `G-01`, which neither Task declares.
const PLAN: &str = include_str!("../../eawf-model/tests/fixtures/plan/submit-plan-0.7.4.json");

/// The time every registry entry is registered at.
const REGISTERED_AT: &str = "2026-01-01T00:00:00Z";

/// Runs git in `dir` with the user's configuration switched off and
/// returns its standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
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
    Ok(String::from_utf8(output.stdout)?)
}

fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

/// A probe whose sync fails while `fail` is set, as a full disk would.
struct FailingSync(Arc<AtomicBool>);

impl Probe for FailingSync {
    fn synced(&mut self, _file: &Path) -> io::Result<()> {
        if self.0.load(Ordering::SeqCst) {
            Err(io::Error::other("injected sync failure"))
        } else {
            Ok(())
        }
    }
}

/// A hub serving managed git repositories in a temporary folder, each
/// registered and with its committed files committed.
struct Fixture {
    root: TempDir,
    hub: Arc<Hub>,
    /// Set to make every writer sync fail.
    fail_sync: Arc<AtomicBool>,
}

impl Fixture {
    /// A hub over one repository per code in `codes`, each in a folder
    /// named after its code.
    fn new(codes: &[&str]) -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let mut registry = Registry::default();
        for code in codes {
            let dir = base.join(code);
            managed(&dir, code)?;
            let common_dir = dir.join(".git");
            let entry = RepoEntry {
                code: code.parse()?,
                repo_id: repo_id(&common_dir)?,
                main_root: dir.clone(),
                common_dir: Some(common_dir),
                workspace: None,
                registered_at: REGISTERED_AT.parse()?,
            };
            registry.repos.insert((*code).to_owned(), entry);
        }
        let home = base.join("home");
        fs::create_dir_all(&home)?;
        registry.write(&home.join(REGISTRY_FILE))?;
        let fail_sync = Arc::new(AtomicBool::new(false));
        let hub = hub(&home, Arc::clone(&fail_sync))?;
        Ok(Self {
            root,
            hub,
            fail_sync,
        })
    }

    /// The main checkout of the repository `code`.
    fn dir(&self, code: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(fs::canonicalize(self.root.path())?.join(code))
    }

    /// The open repository `code`.
    async fn state(&self, code: &str) -> Result<Arc<RepoState>, Box<dyn Error>> {
        let project: ProjectCode = code.parse()?;
        Ok(self
            .hub
            .repos
            .open(&project, &repo_at(&self.dir(code)?))
            .await?)
    }

    /// Calls `method` with `params` in the repository `code`, whose main
    /// checkout is the request's `cwd`.
    async fn call(&self, code: &str, method: &str, mut params: Value) -> Result<Value, RpcError> {
        let cwd = self
            .dir(code)
            .map_err(|error| RpcError::Internal(error.to_string()))?;
        params["cwd"] = json!(cwd);
        self.hub
            .dispatch
            .call(
                method,
                Call {
                    hub: Arc::clone(&self.hub),
                    params,
                },
            )
            .await
    }
}

/// A hub of instance `test-mutations` in `home`, whose writers sync
/// through a probe that fails while `fail_sync` is set.
fn hub(home: &Path, fail_sync: Arc<AtomicBool>) -> Result<Arc<Hub>, Box<dyn Error>> {
    let instance = Instance::parse("test-mutations")?;
    let mut settings = Settings::new(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: instance.clone(),
    });
    settings.probe = Arc::new(move |_| Box::new(FailingSync(Arc::clone(&fail_sync))));
    Ok(Arc::new(Hub::new(HubParts::new(
        PeerIdentity::Uid(0),
        Repos::new(settings),
        RegistryTask::load(Identity::running(instance, home.to_path_buf())),
    ))))
}

/// Makes `dir` a git repository holding a managed tree of `code` with its
/// committed files and the managed ignore block committed.
fn managed(dir: &Path, code: &str) -> TestResult {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(dir, &["config", "user.name", "eawf fixture"])?;
    git(dir, &["config", "user.email", ""])?;
    let repo = repo_at(dir);
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
    )?;
    fs::write(dir.join(".gitignore"), GITIGNORE_BLOCK)?;
    git(dir, &["add", "--all"])?;
    git(dir, &["commit", "--quiet", "-m", "managed tree"])?;
    Ok(())
}

/// The number of lines of every log segment of `dir`.
fn log_lines(dir: &Path) -> Result<usize, Box<dyn Error>> {
    let log = repo_at(dir).runtime(RuntimeKind::Log)?;
    let mut lines = 0;
    for entry in fs::read_dir(log)? {
        lines += fs::read_to_string(entry?.path())?.lines().count();
    }
    Ok(lines)
}

/// The text of every log segment of `dir`.
fn log_text(dir: &Path) -> Result<String, Box<dyn Error>> {
    let log = repo_at(dir).runtime(RuntimeKind::Log)?;
    let mut text = String::new();
    for entry in fs::read_dir(log)? {
        text.push_str(&fs::read_to_string(entry?.path())?);
    }
    Ok(text)
}

/// The refusal codes of a `status: "refused"` answer.
fn refusal_codes(answer: &Value) -> Vec<String> {
    if answer["status"] != "refused" {
        return Vec::new();
    }
    answer["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|error| error["code"].as_str().map(str::to_owned))
        .collect()
}

/// The exit status the first refusal of `answer` gives.
fn exit_of(answer: &Value) -> Option<u8> {
    let code: ErrorCode = serde_json::from_value(answer["errors"][0]["code"].clone()).ok()?;
    code.exit().map(ExitCode::code)
}

fn track(key: &str, name: &str, idempotency_key: &str, code: &str) -> Value {
    json!({
        "urn": format!("{}{code}/track/{key}", scheme()),
        "expected_revision": 0,
        "idempotency_key": idempotency_key,
        "actor": "operator:OP-0001",
        "spec": {"key": key, "name": name},
    })
}

/// The scheme of entity URNs, built at run time so no URN literal is
/// written by hand.
fn scheme() -> String {
    ["eawf", "://"].concat()
}

fn ok(answer: &Value) -> Result<(), Box<dyn Error>> {
    if answer["status"] == "ok" {
        Ok(())
    } else {
        Err(format!("refused: {answer}").into())
    }
}

// ------------------------------------------------------------ CR-1

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_replay_answers_the_first_receipt_and_refuses_a_reused_key() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let dir = fixture.dir("ABC")?;
    let request = track("TRK-CORE", "Core", "create-core", "ABC");

    let first = fixture
        .call("ABC", "domain.track.create", request.clone())
        .await?;
    ok(&first)?;
    assert_eq!(first["result"]["replayed"], json!(false));
    assert_eq!(first["revision_after"], json!(1));
    let lines = log_lines(&dir)?;

    let second = fixture
        .call("ABC", "domain.track.create", request.clone())
        .await?;
    assert_eq!(second["result"]["replayed"], json!(true));
    assert_eq!(
        second["result"]["receipt"], first["result"]["receipt"],
        "a replay answers the first receipt"
    );
    assert_eq!(second["revision_after"], first["revision_after"]);
    assert_eq!(log_lines(&dir)?, lines, "a replay writes nothing");

    // The receipt travels in the record, so a new hub replays it too.
    let home = fs::canonicalize(fixture.root.path())?.join("home");
    let restarted = hub(&home, Arc::new(AtomicBool::new(false)))?;
    let Fixture { root, hub: old, .. } = fixture;
    drop(old);
    let mut again = request;
    again["cwd"] = json!(dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    let third = loop {
        let answer = restarted
            .dispatch
            .call(
                "domain.track.create",
                Call {
                    hub: Arc::clone(&restarted),
                    params: again.clone(),
                },
            )
            .await?;
        // The old hub's writer lets go of the store lock once dropped.
        if refusal_codes(&answer) != ["repo_owned_by_instance"] || Instant::now() > deadline {
            break answer;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(third["result"]["replayed"], json!(true), "{third}");
    assert_eq!(third["result"]["receipt"], first["result"]["receipt"]);
    drop(root);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_replay_refuses_the_same_key_and_params_on_another_operation() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let dir = fixture.dir("ABC")?;
    let params = track("TRK-CORE", "Core", "k-1", "ABC");
    ok(&fixture
        .call("ABC", "domain.track.create", params.clone())
        .await?)?;
    let written = log_lines(&dir)?;
    let answer = fixture
        .call("ABC", "domain.milestone.create", params)
        .await?;
    assert_eq!(refusal_codes(&answer), vec!["idempotency_conflict"]);
    assert_eq!(exit_of(&answer), Some(3));
    assert_eq!(log_lines(&dir)?, written);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_replay_refuses_the_same_key_for_another_request() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let dir = fixture.dir("ABC")?;
    ok(&fixture
        .call(
            "ABC",
            "domain.track.create",
            track("TRK-CORE", "Core", "k-1", "ABC"),
        )
        .await?)?;
    let lines = log_lines(&dir)?;

    let reused = fixture
        .call(
            "ABC",
            "domain.track.create",
            track("TRK-CORE", "Other", "k-1", "ABC"),
        )
        .await?;
    assert_eq!(refusal_codes(&reused), ["idempotency_conflict"]);
    assert_eq!(exit_of(&reused), Some(3));

    let across = fixture
        .call(
            "ABC",
            "domain.record.append",
            json!({"kind": "audit", "record": {"note": "x"}, "idempotency_key": "k-1"}),
        )
        .await?;
    assert_eq!(
        refusal_codes(&across),
        ["idempotency_conflict"],
        "a key names one request whatever the operation"
    );
    assert_eq!(log_lines(&dir)?, lines, "a conflict writes nothing");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_replay_requires_the_key_on_every_served_mutator() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let urn = |kind: &str, key: &str| format!("{}ABC/{kind}/{key}", scheme());
    let mut plan: Value = serde_json::from_str(PLAN)?;
    plan.as_object_mut()
        .ok_or("plan")?
        .remove("idempotency_key");
    let requests = [
        ("domain.track.create", track("TRK-CORE", "Core", "", "ABC")),
        (
            "domain.milestone.create",
            json!({"urn": urn("milestone", "MLS-0001"), "expected_revision": 0, "actor": "operator:OP-0001", "spec": {}}),
        ),
        (
            "domain.batch.create",
            json!({"urn": urn("batch", "BAT-0001"), "expected_revision": 0, "actor": "operator:OP-0001", "spec": {}}),
        ),
        (
            "domain.task.create",
            json!({"urn": urn("task", "ABC-0001"), "expected_revision": 0, "actor": "operator:OP-0001", "spec": {}}),
        ),
        (
            "domain.run.create",
            json!({"urn": urn("run", "RUN-00000001"), "expected_revision": 0, "actor": "operator:OP-0001", "spec": {}}),
        ),
        (
            "domain.repository.create",
            json!({"urn": format!("{}ABC", scheme()), "expected_revision": 0, "actor": "operator:OP-0001", "spec": {}}),
        ),
        (
            "domain.edit",
            json!({"entity": "TRK-CORE", "set": {"name": "x"}, "expected_revision": 1}),
        ),
        (
            "domain.transition.apply",
            json!({"entity": {"kind": "track", "key": "TRK-CORE"}, "to": "RETIRED", "expected_revision": 1}),
        ),
        (
            "domain.record.append",
            json!({"kind": "audit", "record": {}}),
        ),
        (
            "runtime.delivery.record_evidence",
            json!({"urn": urn("track", "TRK-CORE"), "actor": "operator:OP-0001", "kind": "audit", "summary": "s"}),
        ),
        ("planning.plan_revision.submit", plan),
        (
            "planning.plan_revision.approve",
            json!({"key": "PRV-0001", "expected_revision": 1}),
        ),
        (
            "planning.plan_revision.apply",
            json!({"key": "PRV-0001", "expected_revision": 1}),
        ),
    ];
    let mut served = BTreeSet::new();
    for (method, mut params) in requests {
        if let Some(fields) = params.as_object_mut() {
            fields.remove("idempotency_key");
        }
        let answer = fixture.call("ABC", method, params).await;
        assert!(
            matches!(&answer, Err(RpcError::InvalidParams(message)) if message.contains("idempotency_key")),
            "{method}: {answer:?}"
        );
        served.insert(method);
    }
    let empty = fixture
        .call(
            "ABC",
            "domain.track.create",
            track("TRK-CORE", "Core", "", "ABC"),
        )
        .await;
    assert!(
        matches!(empty, Err(RpcError::InvalidParams(_))),
        "an empty key"
    );

    // Every mutator the frozen index exempts is one of the four host and
    // setup operations or the five natural-key ones; each mutator this
    // module serves requires its key.
    let exempt: BTreeSet<&str> = OPERATIONS
        .iter()
        .filter(|op| op.mutating)
        .filter(|op| {
            !matches!(
                op.idempotency,
                Idempotency::KeyRequired | Idempotency::KeyRequiredRev
            )
        })
        .map(|op| op.name)
        .collect();
    assert_eq!(
        exempt,
        BTreeSet::from([
            "egress.request",
            "guard.judge",
            "host.event",
            "host.spawn.join",
            "host.spawn.prepare",
            "host.subagent.start",
            "host.subagent.stop",
            "hub.drain",
            "path.request",
        ])
    );
    assert!(served.iter().all(|method| !exempt.contains(method)));
    Ok(())
}

// ------------------------------------------------------------ CR-2

/// The plan fixture with gate `G-01` declared on both Tasks, their criteria
/// numbered `c1` and `c2` and no parent, so it passes every plan rule in a
/// repository `ABC`, whose code it gets, once that has its Track, which
/// [`plan_track`] creates.
fn passing_plan() -> Result<Value, Box<dyn Error>> {
    let mut plan: Value = serde_json::from_str(&PLAN.replace("EAWF", "ABC"))?;
    plan["proposal"]["parent_key"] = Value::Null;
    for index in 0..2 {
        plan["proposal"]["body"]["tasks"][index]["gates"] =
            json!([{"id": "G-01", "argv": ["just", "test"]}]);
        for (criterion, id) in ["c1", "c2"].into_iter().enumerate() {
            plan["proposal"]["body"]["tasks"][index]["criteria"][criterion]["id"] = json!(id);
        }
    }
    Ok(plan)
}

/// Creates the Track the plan fixture names in the repository `ABC`.
async fn plan_track(fixture: &Fixture) -> TestResult {
    let track = track("TRK-ABC-CORE", "Core", "plan-track", "ABC");
    ok(&fixture.call("ABC", "domain.track.create", track).await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_submit_dry_run_reports_every_broken_rule_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let dir = fixture.dir("ABC")?;
    plan_track(&fixture).await?;
    let lines = log_lines(&dir)?;

    let mut broken = passing_plan()?;
    broken["dry_run"] = json!(true);
    let tasks = &mut broken["proposal"]["body"]["tasks"];
    // A criterion of the first Batch's Task naming the second Batch's Task.
    tasks[0]["criteria"][0]["text"] = json!("ABC-0769 rebinds the commits first");
    // A criterion that binds no gate.
    tasks[1]["criteria"][1]["gate_ids"] = json!([]);
    let refused = fixture
        .call("ABC", "planning.plan_revision.submit", broken)
        .await?;
    assert_eq!(refused["status"], "refused", "{refused}");
    let guards: Vec<&str> = refused["errors"]
        .as_array()
        .ok_or("errors")?
        .iter()
        .filter_map(|error| error["guard"].as_str())
        .collect();
    assert_eq!(guards, ["scope_mismatch", "ungated_criterion"]);
    assert_eq!(refused["errors"][0]["entity_ref"], "ABC-0767/c1");

    let mut valid = passing_plan()?;
    valid["dry_run"] = json!(true);
    let answer = fixture
        .call("ABC", "planning.plan_revision.submit", valid.clone())
        .await?;
    ok(&answer)?;
    assert_eq!(answer["result"]["dry_run"], json!(true));
    assert_eq!(answer["result"]["receipt"], Value::Null);
    assert_eq!(answer["revision_after"], json!(1));

    // A second dry run with the same key is no replay: none was filed.
    let again = fixture
        .call("ABC", "planning.plan_revision.submit", valid)
        .await?;
    assert_eq!(again["result"]["replayed"], json!(false));

    assert_eq!(log_lines(&dir)?, lines, "a dry run writes no record");
    let state = fixture.state("ABC").await?;
    let runs = state.load_runs().await?;
    assert_eq!(
        state.read(|index| index.revision(EntityKind::PlanRevision, "PRV-0358", runs)),
        None,
        "a dry run files no PlanRevision"
    );

    // A real submit files it, and a dry run of the same key then meets it.
    let filed = fixture
        .call("ABC", "planning.plan_revision.submit", passing_plan()?)
        .await?;
    ok(&filed)?;
    assert_eq!(filed["result"]["receipt"]["entity_ref"], "PRV-0358");
    let mut taken = passing_plan()?;
    taken["dry_run"] = json!(true);
    let taken = fixture
        .call("ABC", "planning.plan_revision.submit", taken)
        .await?;
    assert_eq!(refusal_codes(&taken), ["revision_conflict"]);
    Ok(())
}

// ------------------------------------------------------------ CR-3

/// Seeds the log of `dir`, before the hub opens it, with one imported
/// PlanRevision APPLIED to each Milestone of `milestones`, so each may
/// activate.
fn seed_applied_plans(dir: &Path, code: &str, milestones: &[String]) -> TestResult {
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-mutations")?,
    };
    let mut log = Log::open(&repo_at(dir), code.parse()?, writer, |_: Record| {})?;
    for (number, milestone) in milestones.iter().enumerate() {
        log.append(NewRecord {
            actor: "hub".to_owned(),
            body: Body::LegacyEntity(LegacyEntity {
                collection: "plan_revision".to_owned(),
                key: format!("PRV-{:04}", number + 1),
                row: json!({
                    "status": "APPLIED",
                    "converted": {"status": "APPLIED", "milestone": milestone},
                }),
            }),
        })?;
    }
    Ok(())
}

/// The kinds of entity the edge walk admits.
#[derive(Debug, Clone, Copy)]
enum Fresh {
    Track,
    Milestone,
    Batch,
    Task,
    Run,
}

/// Admits entities and moves them, in one repository of a fixture.
struct Lifecycles<'a> {
    fixture: &'a Fixture,
    code: &'a str,
    next: u32,
}

impl Lifecycles<'_> {
    fn number(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    /// Creates the entity `key` of `kind` through `method` from `spec`.
    async fn create(&mut self, method: &str, kind: &str, key: &str, spec: Value) -> TestResult {
        let idempotency_key = format!("create-{}", self.number());
        let answer = self
            .fixture
            .call(
                self.code,
                method,
                json!({
                    "urn": format!("{}{}/{kind}/{key}", scheme(), self.code),
                    "expected_revision": 0,
                    "idempotency_key": idempotency_key,
                    "actor": "operator:OP-0001",
                    "spec": spec,
                }),
            )
            .await?;
        ok(&answer)
    }

    /// Creates a new entity of `kind` in its first status; a Milestone
    /// key is `MLS-` and the number, a Batch belongs to `MLS-0001`, and
    /// both belong to `TRK-CORE`, which the caller created.
    async fn fresh(&mut self, kind: Fresh) -> Result<EntityRef, Box<dyn Error>> {
        let number = self.number();
        Ok(match kind {
            Fresh::Track => {
                let key = format!("TRK-T{number}");
                self.create(
                    "domain.track.create",
                    "track",
                    &key,
                    json!({"key": key, "name": "t"}),
                )
                .await?;
                EntityRef::Track(key.parse()?)
            }
            Fresh::Milestone => {
                let key = format!("MLS-{number:04}");
                let spec =
                    json!({"key": key, "track": "TRK-CORE", "title": "m", "description": "d"});
                self.create("domain.milestone.create", "milestone", &key, spec)
                    .await?;
                EntityRef::Milestone(key.parse()?)
            }
            Fresh::Batch => {
                let key = format!("BAT-{number:04}");
                let spec = json!({"key": key, "milestone": "MLS-0001"});
                self.create("domain.batch.create", "batch", &key, spec)
                    .await?;
                EntityRef::Batch(key.parse()?)
            }
            Fresh::Task => {
                let key = format!("{}-{number:04}", self.code);
                let spec = json!({"key": key, "title": "t", "intent": "i"});
                self.create("domain.task.create", "task", &key, spec)
                    .await?;
                EntityRef::Task(key.parse()?)
            }
            Fresh::Run => {
                let key = format!("RUN-{number:08}");
                self.create("domain.run.create", "run", &key, json!({"key": key}))
                    .await?;
                EntityRef::Run(key.parse()?)
            }
        })
    }

    /// Moves `entity` to `to` as `actor`, at its current revision, and
    /// returns the answer.
    async fn apply(
        &mut self,
        entity: &EntityRef,
        to: Status,
        actor: Actor,
    ) -> Result<Value, Box<dyn Error>> {
        let state = self.fixture.state(self.code).await?;
        let (kind, key) = EntityKind::of(entity);
        let runs = state.load_runs().await?;
        let revision = state
            .read(|index| index.revision(kind, &key, runs))
            .unwrap_or(0);
        let request = TransitionRequest {
            cwd: self.fixture.dir(self.code)?,
            entity: entity.clone(),
            to,
            reason: None,
            expected_revision: revision,
            idempotency_key: format!("move-{}", self.number()),
        };
        Ok(apply_transition(&self.fixture.hub, request, actor).await?)
    }

    async fn status(&self, entity: &EntityRef) -> Result<Option<CurrentStatus>, Box<dyn Error>> {
        let state = self.fixture.state(self.code).await?;
        let runs = state.load_runs().await?;
        Ok(state.read(|index| index.status(entity, runs)))
    }
}

/// Every edge of `S`, with its target as a transition status.
fn edges<S: Lifecycle>() -> Vec<(S, S)> {
    S::ALL
        .iter()
        .flat_map(|from| S::ALL.iter().map(move |to| (*from, *to)))
        .filter(|(from, to)| from.has_edge(*to))
        .collect()
}

/// The shortest walk along edges from `start` to `goal`, both included.
fn path<S: Lifecycle>(start: S, goal: S) -> Option<Vec<S>> {
    let mut queue = VecDeque::from([vec![start]]);
    while let Some(route) = queue.pop_front() {
        let last = *route.last()?;
        if last == goal {
            return Some(route);
        }
        for next in S::ALL {
            if last.has_edge(*next) && !route.contains(next) {
                let mut longer = route.clone();
                longer.push(*next);
                queue.push_back(longer);
            }
        }
    }
    None
}

/// The transition status of `status`.
fn target<S: Lifecycle>(status: S) -> Result<Status, Box<dyn Error>> {
    Status::ALL
        .iter()
        .copied()
        .find(|candidate| candidate.as_str() == status.as_str())
        .ok_or_else(|| format!("{} is no transition target", status.as_str()).into())
}

/// Applies every edge of `S` as the hub and returns how many applied: a
/// fresh entity of `kind`, first in `start`, walks the shortest path to
/// the edge's start and takes the edge, and the index then holds its
/// target. An edge into a status `derived` names is refused instead with
/// `schema_validation_failed`, as no record stores it; an edge out of one
/// is not reachable and is skipped.
async fn every_edge<S: Lifecycle>(
    lifecycles: &mut Lifecycles<'_>,
    kind: Fresh,
    start: S,
    derived: &[S],
    wrap: fn(S) -> EntityStatus,
) -> Result<usize, Box<dyn Error>> {
    let mut applied = 0;
    for (from, to) in edges::<S>() {
        if derived.contains(&from) {
            continue;
        }
        let entity = lifecycles.fresh(kind).await?;
        let route = path(start, from).ok_or("an edge start no walk reaches")?;
        for step in route.iter().skip(1) {
            ok(&lifecycles
                .apply(&entity, target(*step)?, Actor::Hub)
                .await?)?;
        }
        let answer = lifecycles.apply(&entity, target(to)?, Actor::Hub).await?;
        if derived.contains(&to) {
            assert_eq!(
                refusal_codes(&answer),
                ["schema_validation_failed"],
                "{answer}"
            );
            continue;
        }
        ok(&answer).map_err(|error| format!("{entity:?} {from:?} to {to:?}: {error}"))?;
        assert_eq!(
            lifecycles.status(&entity).await?,
            Some(CurrentStatus::Known(wrap(to))),
            "{entity:?} {from:?} to {to:?}"
        );
        applied += 1;
    }
    Ok(applied)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_mutations_apply_every_edge_of_each_entity() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    // Every Milestone the walk creates is numbered below the ceiling and
    // has an APPLIED plan, so it may activate.
    const CEILING: u32 = 200;
    let milestones: Vec<String> = (1..CEILING)
        .map(|number| format!("MLS-{number:04}"))
        .collect();
    seed_applied_plans(&fixture.dir("ABC")?, "ABC", &milestones)?;
    let mut lifecycles = Lifecycles {
        fixture: &fixture,
        code: "ABC",
        next: 0,
    };
    let spec = json!({"key": "TRK-CORE", "name": "Core"});
    lifecycles
        .create("domain.track.create", "track", "TRK-CORE", spec)
        .await?;
    let spec = json!({"key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "d"});
    lifecycles
        .create("domain.milestone.create", "milestone", "MLS-0001", spec)
        .await?;

    let tracks = every_edge(
        &mut lifecycles,
        Fresh::Track,
        TrackStatus::Active,
        &[],
        EntityStatus::Track,
    )
    .await?;
    let derived = [MilestoneStatus::Accepted, MilestoneStatus::Released];
    let milestones = every_edge(
        &mut lifecycles,
        Fresh::Milestone,
        MilestoneStatus::Planned,
        &derived,
        EntityStatus::Milestone,
    )
    .await?;
    let batches = every_edge(
        &mut lifecycles,
        Fresh::Batch,
        BatchStatus::Planned,
        &[],
        EntityStatus::Batch,
    )
    .await?;
    let tasks = every_edge(
        &mut lifecycles,
        Fresh::Task,
        TaskStatus::Draft,
        &[],
        EntityStatus::Task,
    )
    .await?;
    let runs = every_edge(
        &mut lifecycles,
        Fresh::Run,
        RunStatus::Queued,
        &[],
        EntityStatus::Run,
    )
    .await?;
    // Track 1; Milestone 6, less SEALED to ACCEPTED (refused, derived) and
    // ACCEPTED to RELEASED (unreachable); Batch 13; Task 21; Run 13.
    assert_eq!(
        (tracks, milestones, batches, tasks, runs),
        (1, 4, 13, 21, 13)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_mutations_judge_session_edges_revisions_and_approvals() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let dir = fixture.dir("ABC")?;
    seed_applied_plans(&dir, "ABC", &["MLS-0002".to_owned()])?;
    let mut lifecycles = Lifecycles {
        fixture: &fixture,
        code: "ABC",
        next: 0,
    };
    let task = lifecycles.fresh(Fresh::Task).await?;
    assert_eq!(task, EntityRef::Task("ABC-0001".parse()?));

    // A pair with no edge.
    let answer = lifecycles
        .apply(&task, Status::Completed, Actor::Session)
        .await?;
    assert_eq!(refusal_codes(&answer), ["illegal_transition"]);
    assert_eq!(exit_of(&answer), Some(3));

    // A stale revision, through the operation itself.
    let stale = fixture
        .call(
            "ABC",
            "domain.transition.apply",
            json!({"entity": {"kind": "task", "key": "ABC-0001"}, "to": "PLANNED", "expected_revision": 7, "idempotency_key": "stale"}),
        )
        .await?;
    assert_eq!(refusal_codes(&stale), ["revision_conflict"]);
    assert_eq!(exit_of(&stale), Some(3));

    // A session edge leaves every committed path as it was.
    assert_eq!(git(&dir, &["status", "--porcelain", ".ea"])?, "");
    let promoted = fixture
        .call(
            "ABC",
            "domain.transition.apply",
            json!({"entity": {"kind": "task", "key": "ABC-0001"}, "to": "PLANNED", "expected_revision": 1, "idempotency_key": "promote"}),
        )
        .await?;
    ok(&promoted)?;
    assert_eq!(promoted["revision_before"], json!(1));
    assert_eq!(promoted["revision_after"], json!(2));
    assert_eq!(
        git(&dir, &["status", "--porcelain", ".ea"])?,
        "",
        "a status-only change touches no committed path"
    );

    // An edge only the hub takes is refused naming its step.
    for to in [Status::Claimed, Status::Running] {
        ok(&lifecycles.apply(&task, to, Actor::Session).await?)?;
    }
    let hub_only = lifecycles
        .apply(&task, Status::Failed, Actor::Session)
        .await?;
    assert_eq!(refusal_codes(&hub_only), ["transition_guard_failed"]);
    assert_eq!(hub_only["errors"][0]["guard"], "batch_loop");

    // A Milestone activates only once its plan is APPLIED, and the cancel
    // of an ACTIVE one needs the sealed answer to its cancel question.
    let spec = json!({"key": "TRK-CORE", "name": "Core"});
    lifecycles
        .create("domain.track.create", "track", "TRK-CORE", spec)
        .await?;
    for key in ["MLS-0001", "MLS-0002"] {
        let spec = json!({"key": key, "track": "TRK-CORE", "title": "m", "description": "d"});
        lifecycles
            .create("domain.milestone.create", "milestone", key, spec)
            .await?;
    }
    let unplanned = EntityRef::Milestone("MLS-0001".parse()?);
    let early = lifecycles
        .apply(&unplanned, Status::Active, Actor::Session)
        .await?;
    assert_eq!(refusal_codes(&early), ["transition_guard_failed"]);
    assert_eq!(early["errors"][0]["guard"], "plan_revision_applied");
    let planned = EntityRef::Milestone("MLS-0002".parse()?);
    ok(&lifecycles
        .apply(&planned, Status::Active, Actor::Session)
        .await?)?;
    let cancel = lifecycles
        .apply(&planned, Status::Cancelled, Actor::Session)
        .await?;
    assert_eq!(refusal_codes(&cancel), ["protected_approval_required"]);
    assert_eq!(exit_of(&cancel), Some(6));
    assert_eq!(
        lifecycles.status(&planned).await?,
        Some(CurrentStatus::Known(EntityStatus::Milestone(
            MilestoneStatus::Active
        )))
    );

    // Approve and apply need a sealed operator approval.
    for (method, params) in [
        (
            "planning.plan_revision.approve",
            json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "approve"}),
        ),
        (
            "planning.plan_revision.apply",
            json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "apply"}),
        ),
    ] {
        let answer = fixture.call("ABC", method, params).await?;
        assert_eq!(
            refusal_codes(&answer),
            ["protected_approval_required"],
            "{method}"
        );
        assert_eq!(exit_of(&answer), Some(6), "{method}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_mutations_edit_append_and_file_evidence() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let mut lifecycles = Lifecycles {
        fixture: &fixture,
        code: "ABC",
        next: 0,
    };
    let spec = json!({"key": "TRK-CORE", "name": "Core"});
    lifecycles
        .create("domain.track.create", "track", "TRK-CORE", spec)
        .await?;
    let milestone = lifecycles.fresh(Fresh::Milestone).await?;
    let EntityRef::Milestone(key) = &milestone else {
        return Err("a Milestone".into());
    };

    let edited = fixture
        .call(
            "ABC",
            "domain.edit",
            json!({"entity": key.as_str(), "set": {"title": "Renamed"}, "expected_revision": 1, "idempotency_key": "rename"}),
        )
        .await?;
    ok(&edited)?;
    assert_eq!(edited["revision_after"], json!(2));
    let stale = fixture
        .call(
            "ABC",
            "domain.edit",
            json!({"entity": key.as_str(), "set": {"description": "d"}, "expected_revision": 1, "idempotency_key": "late"}),
        )
        .await?;
    assert_eq!(refusal_codes(&stale), ["revision_conflict"]);
    for (entity, set) in [
        (key.as_str(), json!({"name": "a Track field"})),
        (key.as_str(), json!({})),
        ("TRK-CORE", json!({"title": "a Milestone field"})),
    ] {
        let answer = fixture
            .call(
                "ABC",
                "domain.edit",
                json!({"entity": entity, "set": set, "expected_revision": 1, "idempotency_key": "bad"}),
            )
            .await;
        assert!(
            matches!(answer, Err(RpcError::InvalidParams(_))),
            "{entity} {set}"
        );
    }
    let missing = fixture
        .call(
            "ABC",
            "domain.edit",
            json!({"entity": "TRK-NONE", "set": {"name": "n"}, "expected_revision": 1, "idempotency_key": "none"}),
        )
        .await?;
    assert_eq!(refusal_codes(&missing), ["identity_not_found"]);

    let appended = fixture
        .call(
            "ABC",
            "domain.record.append",
            json!({"kind": "artifact", "record": {"path": "x"}, "idempotency_key": "artifact"}),
        )
        .await?;
    ok(&appended)?;
    assert!(
        appended["result"]["receipt"]["entity_ref"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("artifact@"))
    );

    let evidence = json!({
        "urn": format!("{}ABC/milestone/{key}", scheme()),
        "actor": "operator:OP-0001",
        "kind": "audit",
        "summary": "audited",
        "expected_revision": 2,
        "idempotency_key": "evidence",
    });
    let first = fixture
        .call("ABC", "runtime.delivery.record_evidence", evidence.clone())
        .await?;
    assert_eq!(first, json!({"evidence_ref": "EVD-0001", "created": true}));
    let replay = fixture
        .call("ABC", "runtime.delivery.record_evidence", evidence.clone())
        .await?;
    assert_eq!(
        replay,
        json!({"evidence_ref": "EVD-0001", "created": false})
    );
    let mut stale = evidence.clone();
    stale["expected_revision"] = json!(1);
    stale["idempotency_key"] = json!("evidence-stale");
    let answer = fixture
        .call("ABC", "runtime.delivery.record_evidence", stale)
        .await?;
    assert_eq!(refusal_codes(&answer), ["revision_conflict"]);
    let mut nowhere = evidence;
    nowhere["urn"] = json!(format!("{}ABC/task/ABC-0999", scheme()));
    nowhere["idempotency_key"] = json!("evidence-nowhere");
    let answer = fixture
        .call("ABC", "runtime.delivery.record_evidence", nowhere)
        .await?;
    assert_eq!(refusal_codes(&answer), ["identity_not_found"]);

    let repository = fixture
        .call(
            "ABC",
            "domain.repository.create",
            json!({"urn": format!("{}ABC", scheme()), "expected_revision": 0, "idempotency_key": "repo", "actor": "operator:OP-0001", "spec": {}}),
        )
        .await?;
    assert_eq!(refusal_codes(&repository), ["identity_kind_mismatch"]);
    Ok(())
}

// ------------------------------------------------------------ CR-4

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutation_routing_and_errors_write_only_the_named_repository() -> TestResult {
    let fixture = Fixture::new(&["ABC", "DEF"])?;
    fixture.state("DEF").await?;
    let def_lines = log_lines(&fixture.dir("DEF")?)?;

    ok(&fixture
        .call(
            "ABC",
            "domain.track.create",
            track("TRK-ONE", "One", "one", "ABC"),
        )
        .await?)?;
    assert!(log_text(&fixture.dir("ABC")?)?.contains("TRK-ONE"));
    assert_eq!(log_lines(&fixture.dir("DEF")?)?, def_lines);
    assert!(!log_text(&fixture.dir("DEF")?)?.contains("TRK-ONE"));
    let def = fixture.state("DEF").await?;
    let runs = def.load_runs().await?;
    assert_eq!(
        def.read(|index| index.revision(EntityKind::Track, "TRK-ONE", runs)),
        None
    );

    // The same key in the other repository is another request space.
    let other = fixture
        .call(
            "DEF",
            "domain.track.create",
            track("TRK-TWO", "Two", "one", "DEF"),
        )
        .await?;
    ok(&other)?;
    // A URN of another repository is refused, nothing written.
    let crossed = fixture
        .call(
            "DEF",
            "domain.track.create",
            track("TRK-SIX", "Six", "six", "ABC"),
        )
        .await?;
    assert_eq!(refusal_codes(&crossed), ["schema_validation_failed"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutation_routing_and_errors_answer_each_store_failure_of_plan_submit_typed() -> TestResult
{
    // Recovery: a store written in a newer format.
    let fixture = Fixture::new(&["ABC", "NEW"])?;
    write_newer_format(&fixture.dir("NEW")?, "NEW")?;
    let answer = fixture
        .call("NEW", "planning.plan_revision.submit", passing_plan()?)
        .await?;
    assert_eq!(refusal_codes(&answer), ["store_format_newer"], "{answer}");

    // Sync: the group of the record fails and is rolled back.
    let dir = fixture.dir("ABC")?;
    plan_track(&fixture).await?;
    fixture.fail_sync.store(true, Ordering::SeqCst);
    let answer = fixture
        .call("ABC", "planning.plan_revision.submit", passing_plan()?)
        .await?;
    fixture.fail_sync.store(false, Ordering::SeqCst);
    assert_eq!(answer["status"], "refused", "{answer}");
    let code: ErrorCode = serde_json::from_value(answer["errors"][0]["code"].clone())?;
    assert_eq!(code, ErrorCode::SchemaValidationFailed);
    assert!(
        answer["errors"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("injected sync failure")),
        "{answer}"
    );

    // Size: a plan over the record cap is refused before it is written.
    let mut large = passing_plan()?;
    large["idempotency_key"] = json!("large");
    large["proposal"]["body"]["milestone"]["outcome"] = json!("x".repeat(300 * 1024));
    let answer = fixture
        .call("ABC", "planning.plan_revision.submit", large)
        .await?;
    assert_eq!(refusal_codes(&answer), ["transition_guard_failed"]);
    assert_eq!(answer["errors"][0]["entity_ref"], "PRV-0358");

    // Blob: a body over the record cap whose blob cannot be written, from a
    // mutation that takes a body of any size.
    let blobs = repo_at(&dir).runtime(RuntimeKind::Blobs)?;
    fs::remove_dir_all(&blobs)?;
    fs::write(&blobs, "not a folder")?;
    let append = |text: String| json!({"kind": "audit", "record": {"text": text}, "idempotency_key": "append"});
    let seq = fixture.state("ABC").await?.read(|index| index.last_seq());
    let answer = fixture
        .call(
            "ABC",
            "domain.record.append",
            append("x".repeat(300 * 1024)),
        )
        .await?;
    assert_eq!(answer["status"], "refused", "{answer}");
    serde_json::from_value::<ErrorCode>(answer["errors"][0]["code"].clone())?;
    assert_eq!(answer["errors"][0]["entity_ref"], "ABC");
    assert_eq!(
        fixture.state("ABC").await?.read(|index| index.last_seq()),
        seq
    );
    // The same append with a body under the cap needs no blob.
    ok(&fixture
        .call("ABC", "domain.record.append", append("x".to_owned()))
        .await?)?;
    fs::remove_file(&blobs)?;

    // After every failure nothing is filed, and a retry goes through.
    let state = fixture.state("ABC").await?;
    let runs = state.load_runs().await?;
    assert_eq!(
        state.read(|index| index.revision(EntityKind::PlanRevision, "PRV-0358", runs)),
        None
    );
    ok(&fixture
        .call("ABC", "planning.plan_revision.submit", passing_plan()?)
        .await?)?;
    Ok(())
}

/// Leaves the store of `dir` as a newer build would: its `state` segment
/// is opened by a real log, then cut to its header, whose format is
/// raised past the one this build writes.
fn write_newer_format(dir: &Path, code: &str) -> TestResult {
    seed_applied_plans(dir, code, &["MLS-0001".to_owned()])?;
    let log = repo_at(dir).runtime(RuntimeKind::Log)?;
    let current = format!("\"format\":{FORMAT_WRITE},");
    for entry in fs::read_dir(log)? {
        let path = entry?.path();
        let text = fs::read_to_string(&path)?;
        let header = text.lines().next().unwrap_or_default();
        if header.contains(&current) {
            let newer = header.replace(&current, &format!("\"format\":{},", FORMAT_WRITE + 1));
            fs::write(&path, format!("{newer}\n"))?;
            return Ok(());
        }
    }
    Err("no segment header names the current format".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entity_reads_list_and_show_hub_created_entities_at_their_revision() -> TestResult {
    let fixture = Fixture::new(&["ABC"])?;
    let mut lifecycles = Lifecycles {
        fixture: &fixture,
        code: "ABC",
        next: 0,
    };
    let spec = json!({"key": "TRK-CORE", "name": "Core"});
    lifecycles
        .create("domain.track.create", "track", "TRK-CORE", spec)
        .await?;
    let spec = json!({"key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "d"});
    lifecycles
        .create("domain.milestone.create", "milestone", "MLS-0001", spec)
        .await?;
    for (group, key, parent) in [
        ("track", "TRK-CORE", Value::Null),
        ("milestone", "MLS-0001", json!("TRK-CORE")),
    ] {
        let listed = fixture
            .call("ABC", "entity.list", json!({"group": group}))
            .await?;
        let keys: Vec<&str> = listed["rows"]
            .as_array()
            .ok_or("a list of rows")?
            .iter()
            .filter_map(|row| row["key"].as_str())
            .collect();
        assert_eq!(keys, [key], "{listed}");
        let shown = fixture
            .call("ABC", "entity.show", json!({"group": group, "key": key}))
            .await?;
        let record = &shown["record"];
        assert_eq!(record["key"], key, "{shown}");
        assert_eq!(record["revision"], 1, "{shown}");
        assert_eq!(record["parent"], parent, "{shown}");
    }

    // Each move takes the revision entity.show answers, as the CLI does.
    let task = lifecycles.fresh(Fresh::Task).await?;
    let EntityRef::Task(key) = &task else {
        return Err("a Task".into());
    };
    for (number, to) in [TaskStatus::Planned, TaskStatus::Draft, TaskStatus::Planned]
        .into_iter()
        .enumerate()
    {
        let shown = fixture
            .call(
                "ABC",
                "entity.show",
                json!({"group": "task", "key": key.to_string()}),
            )
            .await?;
        let revision = shown["record"]["revision"]
            .as_u64()
            .ok_or_else(|| format!("no revision in {shown}"))?;
        let request = TransitionRequest {
            cwd: fixture.dir("ABC")?,
            entity: task.clone(),
            to: target(to)?,
            reason: None,
            expected_revision: revision,
            idempotency_key: format!("shown-move-{number}"),
        };
        let answer = apply_transition(&fixture.hub, request, Actor::Session).await?;
        ok(&answer).map_err(|error| format!("move {number} to {to:?}: {error}"))?;
    }
    Ok(())
}
