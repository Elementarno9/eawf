//! The fold of `plan.applied`: one record files the Milestone, its Batches
//! and Tasks, moves the parent plan and the dropped Tasks, and gives the
//! same index after a hub restart; the detail routes show what it filed.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::index::{CurrentStatus, EntityKind, Index, RunsLoaded};
use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::snapshot::Status;
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo};
use eawf_model::plan::PlanRevisionProposal;
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, MilestoneStatus, PlanRevisionStatus, TaskStatus,
};
use eawf_store::committed;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    Body, EntityRow, EntityStatusSet, LegacyEntity, Moved, Payload, PlanApplied, PlanSubmitted,
    Record, RequestStamp, StatusMove, TaskStatusSet, UtcMillis, WriterInfo,
};
use eawf_store::registry::{Registry, RepoEntry, Workspace, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// A plan submission whose proposal the tests file under their own keys.
const PLAN: &str = include_str!("../../eawf-model/tests/fixtures/plan/submit-plan-0.7.4.json");

/// The project code of the fixture repository.
const PROJECT: &str = "ABC";

/// The workspace the fixture repository is the one member of.
const WORKSPACE: &str = "WS";

/// The commit the fixture Milestone is based on.
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";

/// The longest a test waits for the store lock of a stopped hub.
const PATIENCE: Duration = Duration::from_secs(20);

/// A managed repository outside git, registered in a hub home.
struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            root: tempfile::tempdir()?,
        };
        let main = fixture.home()?.join("main");
        fs::create_dir_all(&main)?;
        let repo = repo_at(&main);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{PROJECT}\"\n"),
        )?;
        let entry = RepoEntry {
            code: PROJECT.parse()?,
            repo_id: repo_id(&main)?,
            main_root: main,
            common_dir: None,
            workspace: Some(WORKSPACE.parse()?),
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [(PROJECT.to_owned(), entry)].into_iter().collect(),
            workspaces: [(
                WORKSPACE.to_owned(),
                Workspace {
                    key: WORKSPACE.parse()?,
                    title: None,
                    charter: None,
                    members: vec![PROJECT.parse()?],
                },
            )]
            .into_iter()
            .collect(),
            ..Registry::default()
        }
        .write(&fixture.home()?.join(REGISTRY_FILE))?;
        Ok(fixture)
    }

    fn home(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(fs::canonicalize(self.root.path())?)
    }

    fn main(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(fs::canonicalize(self.root.path().join("main"))?)
    }

    /// Starts a hub over the repository.
    fn hub(&self) -> Result<Arc<Hub>, Box<dyn Error>> {
        let instance = Instance::parse("test")?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        });
        Ok(Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(Identity::running(instance, self.home()?)),
        ))))
    }

    /// Opens the repository in `hub`, waiting while a stopped hub still
    /// holds its store.
    async fn state(&self, hub: &Arc<Hub>) -> Result<Arc<RepoState>, Box<dyn Error>> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match repo_for(hub, &self.main()?).await {
                Ok(state) => return Ok(state),
                Err(refusal) if Instant::now() > deadline => {
                    return Err(format!("{refusal:?}").into());
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }

    async fn call(
        &self,
        hub: &Arc<Hub>,
        method: &str,
        mut params: Value,
    ) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main()?);
        let call = Call {
            hub: Arc::clone(hub),
            params,
        };
        hub.dispatch
            .call(method, call)
            .await
            .map_err(|error| format!("{method}: {error:?}").into())
    }

    /// Folds the committed `state` stream as recovery does, with the `run`
    /// stream left on disk.
    fn folded(&self) -> Result<Index, Box<dyn Error>> {
        let mut index = Index::default();
        index.defer_runs();
        for record in committed::read(&repo_at(&self.main()?))?.state {
            index.apply(record);
        }
        Ok(index)
    }
}

fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

/// `plan.submitted` of the plan `key` for MLS-0001.
fn submitted(key: &str, parent: Option<&str>) -> Result<Body, Box<dyn Error>> {
    let plan: Value = serde_json::from_str(PLAN)?;
    let mut proposal = plan.get("proposal").cloned().unwrap_or(plan);
    proposal["key"] = json!(key);
    proposal["parent_key"] = json!(parent);
    proposal["body"]["milestone"]["key"] = json!("MLS-0001");
    let proposal: PlanRevisionProposal = serde_json::from_value(proposal)?;
    Ok(Body::PlanSubmitted(PlanSubmitted {
        request: RequestStamp::new("submit", key, &json!({}))?,
        status: PlanRevisionStatus::Validated,
        proposal: Box::new(proposal),
    }))
}

fn milestone() -> Value {
    json!({
        "key": "MLS-0001",
        "track": "TRK-CORE",
        "title": "Ship the parser",
        "description": "",
        "status": "ACTIVE",
        "branch": "feature/parser",
        "base": BASE,
    })
}

fn batch(key: &str, title: &str) -> Value {
    json!({"key": key, "milestone": "MLS-0001", "status": "PLANNED", "title": title})
}

/// A Task whose one criterion names its one gate.
fn task(key: &str, batch: &str, depends_on: &[&str]) -> Value {
    let mut row = json!({
        "key": key,
        "title": format!("Do {key}"),
        "kind": "feature",
        "origin": null,
        "intent": "i",
        "criteria": [{"id": "c1", "text": "it works", "gate_ids": ["G-01"]}],
        "write_claims": ["src/"],
        "batch": batch,
        "gates": [{"id": "G-01", "argv": ["just", "test"]}],
        "status": "PLANNED",
    });
    if !depends_on.is_empty() {
        row["depends_on"] = json!(depends_on);
    }
    row
}

fn applied(data: Value) -> Result<Body, Box<dyn Error>> {
    Ok(Body::PlanApplied(Box::new(serde_json::from_value::<
        PlanApplied,
    >(data)?)))
}

/// The first plan: three Batches, not in key order, and four Tasks.
fn first_plan() -> Result<Body, Box<dyn Error>> {
    applied(json!({
        "plan": "PRV-0001",
        "milestone": milestone(),
        "batches": [
            batch("BAT-0002", "Parse"),
            batch("BAT-0001", "Print"),
            batch("BAT-0003", "Polish"),
        ],
        "tasks": [
            task("ABC-0002", "BAT-0002", &[]),
            task("ABC-0001", "BAT-0002", &["ABC-0002"]),
            task("ABC-0003", "BAT-0001", &["ABC-0001"]),
            task("ABC-0004", "BAT-0003", &[]),
        ],
        "cancelled": [],
        "request": RequestStamp::new("apply", "apply-1", &json!({}))?,
    }))
}

/// The child plan: one Batch more, and two of the parent's Tasks dropped,
/// which empties BAT-0003 but not BAT-0002.
fn child_plan() -> Result<Body, Box<dyn Error>> {
    applied(json!({
        "plan": "PRV-0002",
        "supersedes": "PRV-0001",
        "milestone": milestone(),
        "batches": [batch("BAT-0004", "Extend")],
        "tasks": [task("ABC-0005", "BAT-0004", &["ABC-0002"])],
        "cancelled": ["ABC-0001", "ABC-0004"],
    }))
}

async fn commit(state: &RepoState, body: Body) -> TestResult {
    let record = NewRecord {
        actor: "hub".to_owned(),
        body,
    };
    state.submit(record)?.await?;
    Ok(())
}

fn record(seq: u64, body: Body) -> Result<Record, Box<dyn Error>> {
    Ok(Record {
        seq,
        prev: None,
        at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned())?,
        actor: "hub".to_owned(),
        repo: PROJECT.parse()?,
        payload: Payload::Inline(body),
    })
}

fn status(
    index: &Index,
    entity: &EntityRef,
    runs: RunsLoaded,
) -> Result<EntityStatus, Box<dyn Error>> {
    match index.status(entity, runs) {
        Some(CurrentStatus::Known(status)) => Ok(status),
        other => Err(format!("{entity:?} has the status {other:?}").into()),
    }
}

fn task_status(index: &Index, key: &str, runs: RunsLoaded) -> Result<EntityStatus, Box<dyn Error>> {
    status(index, &EntityRef::Task(key.parse()?), runs)
}

fn batch_status(
    index: &Index,
    key: &str,
    runs: RunsLoaded,
) -> Result<EntityStatus, Box<dyn Error>> {
    status(index, &EntityRef::Batch(key.parse()?), runs)
}

/// Asserts everything the two plans leave in `index`.
fn assert_both_plans(index: &Index, runs: RunsLoaded) -> TestResult {
    let plan = |key: &str| index.plan(key).map(|(_, status)| status);
    assert_eq!(plan("PRV-0001"), Some(PlanRevisionStatus::Superseded));
    assert_eq!(plan("PRV-0002"), Some(PlanRevisionStatus::Applied));
    assert_eq!(
        index
            .plan("PRV-0002")
            .and_then(|(proposal, _)| proposal.parent_key.as_ref())
            .map(|key| key.as_str()),
        Some("PRV-0001")
    );
    assert_eq!(
        index.milestone_plan("MLS-0001"),
        Some(PlanRevisionStatus::Applied)
    );

    let Some(EntityRow::Milestone(row)) = index.row(EntityKind::Milestone, "MLS-0001") else {
        return Err("no Milestone row".into());
    };
    assert_eq!(row.branch.as_deref(), Some("feature/parser"));
    assert_eq!(row.base.as_ref().map(|base| base.as_str()), Some(BASE));
    assert_eq!(
        status(index, &EntityRef::Milestone(row.key.clone()), runs)?,
        EntityStatus::Milestone(MilestoneStatus::Active)
    );

    let batches: Vec<&str> = index
        .milestone_batches("MLS-0001")
        .iter()
        .map(|key| key.as_str())
        .collect();
    assert_eq!(batches, ["BAT-0002", "BAT-0001", "BAT-0003", "BAT-0004"]);
    let tasks: Vec<&str> = index
        .batch_tasks("BAT-0002")
        .iter()
        .map(|key| key.as_str())
        .collect();
    assert_eq!(tasks, ["ABC-0002", "ABC-0001"]);
    assert!(index.batch_tasks("BAT-0009").is_empty());
    assert_eq!(
        index.batch_milestone("BAT-0004").map(|key| key.as_str()),
        Some("MLS-0001")
    );
    assert_eq!(index.batch_milestone("BAT-0009"), None);

    let Some(EntityRow::Task(row)) = index.row(EntityKind::Task, "ABC-0003") else {
        return Err("no Task row".into());
    };
    assert_eq!(row.depends_on, ["ABC-0001".parse()?]);
    assert_eq!(row.gates[0].argv.as_slice(), ["just", "test"]);
    assert_eq!(row.criteria[0].gate_ids, ["G-01"]);

    let planned = EntityStatus::Task(TaskStatus::Planned);
    let cancelled = EntityStatus::Task(TaskStatus::Cancelled);
    for (key, expected) in [
        ("ABC-0001", cancelled),
        ("ABC-0002", planned),
        ("ABC-0003", planned),
        ("ABC-0004", cancelled),
        ("ABC-0005", planned),
    ] {
        assert_eq!(task_status(index, key, runs)?, expected, "{key}");
    }
    for (key, expected) in [
        ("BAT-0001", BatchStatus::Planned),
        ("BAT-0002", BatchStatus::Planned),
        ("BAT-0003", BatchStatus::Cancelled),
        ("BAT-0004", BatchStatus::Planned),
    ] {
        assert_eq!(
            batch_status(index, key, runs)?,
            EntityStatus::Batch(expected),
            "{key}"
        );
    }

    let (_, receipt) = index
        .answered("apply-1", runs)
        .ok_or("the apply has no receipt")?;
    assert_eq!(receipt.entity_ref, "PRV-0001");
    assert_eq!(
        (receipt.revision_before, receipt.revision_after),
        (Some(1), Some(2))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_gives_the_same_rows_after_a_hub_restart() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    for body in [
        submitted("PRV-0001", None)?,
        first_plan()?,
        submitted("PRV-0002", Some("PRV-0001"))?,
        child_plan()?,
    ] {
        commit(&state, body).await?;
    }
    assert_eq!(fixture.folded()?, fixture.folded()?);
    let folded = fixture.folded()?;
    assert!(state.read(|index| index.created_rows().eq(folded.created_rows())));
    let runs = state.load_runs().await?;
    state.read(|index| assert_both_plans(index, runs))?;
    drop(state);
    drop(hub);

    let restarted = fixture.hub()?;
    let state = fixture.state(&restarted).await?;
    assert!(state.read(|index| *index == folded));
    let runs = state.load_runs().await?;
    state.read(|index| assert_both_plans(index, runs))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_shows_batch_gates_and_title_in_the_detail_routes() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    commit(&state, first_plan()?).await?;

    let task = fixture
        .call(
            &hub,
            "projection.read",
            json!({"route": "task.detail", "key": "ABC-0003"}),
        )
        .await?;
    let row = &task["rows"][0];
    assert_eq!(row["key"], "ABC-0003");
    assert_eq!(row["parent_key"], "BAT-0001");
    let facts = &row["facts"];
    assert_eq!(facts["batch"], "BAT-0001");
    assert_eq!(facts["depends_on"], "ABC-0001");
    assert_eq!(facts["gate.1"], "G-01 \u{b7} just test");

    let batch = fixture
        .call(
            &hub,
            "projection.read",
            json!({"route": "batch.detail", "key": "BAT-0002"}),
        )
        .await?;
    let rows = batch["rows"].as_array().ok_or("rows")?;
    let keys: Vec<&str> = rows.iter().filter_map(|row| row["key"].as_str()).collect();
    assert_eq!(keys, ["BAT-0002", "ABC-0001", "ABC-0002"]);
    assert_eq!(rows[0]["title"], "Parse");
    assert_eq!(rows[0]["parent_key"], "MLS-0001");
    assert_eq!(rows[0]["facts"]["tasks"], "2");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_leaves_a_created_task_without_a_batch_or_gates() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let create = |key: &str, criterion: Value| {
        let scheme = ["eawf", "://"].concat();
        json!({
            "urn": format!("{scheme}{PROJECT}/task/{key}"),
            "expected_revision": 0,
            "idempotency_key": key,
            "actor": "operator:OP-0001",
            "spec": {"key": key, "title": "t", "intent": "i", "criteria": [criterion]},
        })
    };
    let made = fixture
        .call(
            &hub,
            "domain.task.create",
            create("ABC-0001", json!({"id": "c1", "text": "it works"})),
        )
        .await?;
    assert_eq!(made["status"], "ok", "{made}");
    // A created Task declares no gate, so a criterion can name none.
    let refused = fixture
        .call(
            &hub,
            "domain.task.create",
            create(
                "ABC-0002",
                json!({"id": "c1", "text": "it works", "gate_ids": ["G-01"]}),
            ),
        )
        .await?;
    assert_eq!(refused["errors"][0]["code"], "schema_validation_failed");

    let shown = fixture
        .call(&hub, "projection.read", json!({"route": "task.detail"}))
        .await?;
    let rows = shown["rows"].as_array().ok_or("rows")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["parent_key"], Value::Null);
    assert_eq!(rows[0]["facts"].get("batch"), None);
    Ok(())
}

#[test]
fn plan_applied_fold_replaces_an_imported_milestone_and_draft_task() -> TestResult {
    let legacy = |collection: &str, key: &str, status: &str| {
        Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row: json!({"key": key, "status": status, "revision": 3}),
        })
    };
    let mut index = Index::default();
    let bodies = [
        legacy("milestone", "MLS-0001", "PLANNED"),
        legacy("task", "ABC-0002", "DRAFT"),
        first_plan()?,
    ];
    for (seq, body) in (0..).zip(bodies) {
        index.apply(record(seq, body)?);
    }
    let runs = index.runs_loaded().ok_or("no stream is deferred")?;
    assert!(index.entity("milestone", "MLS-0001").is_none());
    assert!(index.entity("task", "ABC-0002").is_none());
    assert_eq!(
        index.revision(EntityKind::Milestone, "MLS-0001", runs),
        Some(4)
    );
    assert_eq!(index.revision(EntityKind::Task, "ABC-0002", runs), Some(4));
    assert_eq!(
        task_status(&index, "ABC-0002", runs)?,
        EntityStatus::Task(TaskStatus::Planned)
    );
    Ok(())
}

#[test]
fn plan_applied_fold_supersedes_an_imported_parent() -> TestResult {
    let mut index = Index::default();
    let parent = Body::LegacyEntity(LegacyEntity {
        collection: "plan_revision".to_owned(),
        key: "PRV-0001".to_owned(),
        row: json!({"converted": {"status": "APPLIED", "milestone": "MLS-0001"}}),
    });
    index.apply(record(0, parent)?);
    assert_eq!(
        index.milestone_plan("MLS-0001"),
        Some(PlanRevisionStatus::Applied)
    );
    let mut child = child_plan()?;
    if let Body::PlanApplied(applied) = &mut child {
        applied.cancelled.clear();
        applied.plan = "PRV-0000".parse()?;
    }
    index.apply(record(1, child)?);
    // PRV-0000 was never submitted here, so only the parent's status shows.
    assert_eq!(
        index.milestone_plan("MLS-0001"),
        Some(PlanRevisionStatus::Superseded)
    );
    Ok(())
}

#[test]
fn plan_applied_fold_cancels_a_batch_only_when_its_last_task_goes() -> TestResult {
    let mut index = Index::default();
    // One Task of BAT-0002 was cancelled before the child plan dropped the
    // other.
    let earlier = Body::TaskStatus(TaskStatusSet {
        task: "ABC-0002".parse()?,
        status: TaskStatus::Cancelled,
        request: None,
    });
    for (seq, body) in (0..).zip([first_plan()?, earlier]) {
        index.apply(record(seq, body)?);
    }
    let runs = index.runs_loaded().ok_or("no stream is deferred")?;
    assert_eq!(
        batch_status(&index, "BAT-0002", runs)?,
        EntityStatus::Batch(BatchStatus::Planned)
    );
    index.apply(record(2, child_plan()?)?);
    assert_eq!(
        batch_status(&index, "BAT-0002", runs)?,
        EntityStatus::Batch(BatchStatus::Cancelled)
    );
    Ok(())
}

/// An imported row of `collection`, its references converted.
fn imported(collection: &str, key: &str, status: &str, converted: Value) -> Body {
    Body::LegacyEntity(LegacyEntity {
        collection: collection.to_owned(),
        key: key.to_owned(),
        row: json!({"key": key, "status": status, "converted": converted}),
    })
}

/// Commits `bodies` to a fresh repository and asserts that the status
/// snapshot names `active` as the open Milestone, and the workspace row
/// `shown` with its status.
async fn assert_open_milestone(
    bodies: Vec<Body>,
    active: Option<&str>,
    shown: (&str, &str),
) -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    for body in bodies {
        commit(&state, body).await?;
    }
    let status = state.read(|index| Status::of(index, state.project(), String::new()));
    let open = status.milestone.map(|open| (open.key, open.status));
    assert_eq!(
        open,
        active.map(|key| (key.to_owned(), "ACTIVE".to_owned()))
    );
    let workspace = fixture
        .call(
            &hub,
            "projection.read",
            json!({"route": "workspace", "key": WORKSPACE}),
        )
        .await?;
    let facts = &workspace["rows"][0]["facts"];
    assert_eq!(
        (&facts["milestone"], &facts["milestone_status"]),
        (&json!(shown.0), &json!(shown.1)),
        "{workspace}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_shows_a_new_milestone_as_the_open_one() -> TestResult {
    assert_open_milestone(
        vec![first_plan()?],
        Some("MLS-0001"),
        ("MLS-0001", "ACTIVE"),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_keeps_an_adopted_milestone_the_open_one() -> TestResult {
    let old = imported("milestone", "MLS-0001", "ACTIVE", json!({}));
    let mut child = child_plan()?;
    if let Body::PlanApplied(applied) = &mut child {
        applied.cancelled.clear();
    }
    assert_open_milestone(vec![old, child], Some("MLS-0001"), ("MLS-0001", "ACTIVE")).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_leaves_a_moved_imported_milestone_out_of_the_open_ones() -> TestResult {
    let old = imported("milestone", "MLS-0002", "ACTIVE", json!({}));
    let next = imported("milestone", "MLS-0003", "PLANNED", json!({}));
    let cancelled = Body::EntityStatus(EntityStatusSet {
        request: RequestStamp::new("move", "move-1", &json!({}))?,
        entity: StatusMove::Milestone(Moved {
            key: "MLS-0002".parse()?,
            from: MilestoneStatus::Active.try_into()?,
            to: MilestoneStatus::Cancelled.try_into()?,
        }),
    });
    assert_open_milestone(vec![old, next, cancelled], None, ("MLS-0003", "PLANNED")).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_keeps_the_track_of_an_adopted_milestones_batch() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    for body in [
        imported(
            "milestone",
            "MLS-0001",
            "PLANNED",
            json!({"track": "TRK-CORE"}),
        ),
        imported(
            "batch",
            "BAT-0009",
            "PLANNED",
            json!({"milestone": "MLS-0001"}),
        ),
        first_plan()?,
    ] {
        commit(&state, body).await?;
    }
    // The imported Batch, and one the plan made.
    for key in ["BAT-0009", "BAT-0002"] {
        let shown = fixture
            .call(
                &hub,
                "projection.read",
                json!({"route": "batch.detail", "key": key}),
            )
            .await?;
        assert_eq!(shown["rows"][0]["key"], key);
        assert_eq!(shown["rows"][0]["facts"]["track"], "TRK-CORE", "{shown}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_shows_only_an_exclusive_task_as_exclusive() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    let mut plan = first_plan()?;
    if let Body::PlanApplied(applied) = &mut plan {
        applied.tasks[0].exclusive = true;
    }
    commit(&state, plan).await?;
    for (key, exclusive) in [("ABC-0002", Some("true")), ("ABC-0001", None)] {
        let shown = fixture
            .call(
                &hub,
                "projection.read",
                json!({"route": "task.detail", "key": key}),
            )
            .await?;
        let facts = &shown["rows"][0]["facts"];
        assert_eq!(facts["batch"], "BAT-0002");
        assert_eq!(
            facts.get("exclusive").and_then(Value::as_str),
            exclusive,
            "{key}"
        );
    }
    Ok(())
}

#[test]
fn plan_applied_fold_leaves_an_emptied_active_batch_active() -> TestResult {
    let mut index = Index::default();
    let activated = Body::EntityStatus(EntityStatusSet {
        request: RequestStamp::new("move", "move-1", &json!({}))?,
        entity: StatusMove::Batch(Moved {
            key: "BAT-0003".parse()?,
            from: BatchStatus::Planned,
            to: BatchStatus::Active,
        }),
    });
    for (seq, body) in (0..).zip([first_plan()?, activated, child_plan()?]) {
        index.apply(record(seq, body)?);
    }
    let runs = index.runs_loaded().ok_or("no stream is deferred")?;
    assert_eq!(
        task_status(&index, "ABC-0004", runs)?,
        EntityStatus::Task(TaskStatus::Cancelled)
    );
    assert_eq!(
        batch_status(&index, "BAT-0003", runs)?,
        EntityStatus::Batch(BatchStatus::Active)
    );
    Ok(())
}

#[test]
fn plan_applied_fold_counts_a_cancel_as_one_revision() -> TestResult {
    let mut index = Index::default();
    for (seq, body) in (0..).zip([first_plan()?, child_plan()?]) {
        index.apply(record(seq, body)?);
    }
    let runs = index.runs_loaded().ok_or("no stream is deferred")?;
    for (key, revision) in [("ABC-0004", 2), ("ABC-0002", 1)] {
        assert_eq!(
            index.revision(EntityKind::Task, key, runs),
            Some(revision),
            "{key}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_counts_the_batches_in_flight_by_their_current_status() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    let moved = |key: &str, from: BatchStatus, to: BatchStatus| -> Result<Body, Box<dyn Error>> {
        Ok(Body::EntityStatus(EntityStatusSet {
            request: RequestStamp::new("move", key, &json!({}))?,
            entity: StatusMove::Batch(Moved {
                key: key.parse()?,
                from,
                to,
            }),
        }))
    };
    // In flight: BAT-0001 and BAT-0002 of the plan and the imported
    // BAT-0008. BAT-0009 and BAT-0003 have ended since.
    for body in [
        imported("batch", "BAT-0008", "ACTIVE", json!({})),
        imported("batch", "BAT-0009", "ACTIVE", json!({})),
        first_plan()?,
        moved("BAT-0001", BatchStatus::Planned, BatchStatus::Active)?,
        moved("BAT-0002", BatchStatus::Planned, BatchStatus::Active)?,
        moved("BAT-0009", BatchStatus::Active, BatchStatus::Cancelled)?,
        moved("BAT-0003", BatchStatus::Planned, BatchStatus::Cancelled)?,
    ] {
        commit(&state, body).await?;
    }
    let workspace = fixture
        .call(
            &hub,
            "projection.read",
            json!({"route": "workspace", "key": WORKSPACE}),
        )
        .await?;
    let facts = &workspace["rows"][0]["facts"];
    assert_eq!(facts["batches_in_flight"], "3", "{workspace}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_applied_fold_keeps_the_imported_batches_of_a_milestone_a_plan_extends() -> TestResult
{
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    let under = json!({"milestone": "MLS-0001"});
    for body in [
        imported(
            "milestone",
            "MLS-0001",
            "ACTIVE",
            json!({"batches": ["BAT-0009", "BAT-0007"]}),
        ),
        imported("batch", "BAT-0007", "COMPLETED", under.clone()),
        imported("batch", "BAT-0009", "COMPLETED", under),
        imported(
            "batch",
            "BAT-0008",
            "COMPLETED",
            json!({"milestone": "MLS-0002"}),
        ),
    ] {
        commit(&state, body).await?;
    }
    let batches = async || -> Result<Value, Box<dyn Error>> {
        let params = json!({"group": "milestone", "key": "MLS-0001"});
        let mut shown = fixture.call(&hub, "entity.show", params).await?;
        Ok(shown["record"]["detail"]["milestone"]["batches"].take())
    };
    assert_eq!(batches().await?, json!(["BAT-0009", "BAT-0007"]));

    let mut child = child_plan()?;
    if let Body::PlanApplied(applied) = &mut child {
        applied.cancelled.clear();
    }
    commit(&state, child).await?;
    assert_eq!(
        batches().await?,
        json!(["BAT-0009", "BAT-0007", "BAT-0004"])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_rows_show_the_values_they_state_themselves() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = fixture.state(&hub).await?;
    for (collection, key, row) in [
        (
            "milestone",
            "MLS-0001",
            json!({"status": "ACTIVE", "target_date": "2026-11-05"}),
        ),
        (
            "batch",
            "BAT-0001",
            json!({"status": "ACTIVE", "target_branch": "feature/old",
                "converted": {"milestone": "MLS-0001"}}),
        ),
        (
            "task",
            "ABC-0001",
            json!({"status": "PLANNED", "priority": "P3", "converted": {"batch": "BAT-0001"}}),
        ),
    ] {
        let body = Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row,
        });
        commit(&state, body).await?;
    }

    for (route, key, fact, value) in [
        (
            "milestone.acceptance",
            "MLS-0001",
            "target_date",
            "2026-11-05",
        ),
        ("batch.detail", "BAT-0001", "target_branch", "feature/old"),
        ("task.detail", "ABC-0001", "priority", "P3"),
    ] {
        let read = fixture
            .call(&hub, "projection.read", json!({"route": route, "key": key}))
            .await?;
        let rows = read["rows"].as_array().ok_or("rows")?;
        let row = rows.iter().find(|row| row["key"] == key);
        let row = row.ok_or_else(|| format!("{key}: {read}"))?;
        assert_eq!(row["facts"][fact], value, "{row}");
    }
    let shown = fixture
        .call(
            &hub,
            "entity.show",
            json!({"group": "task", "key": "ABC-0001"}),
        )
        .await?;
    assert_eq!(shown["record"]["detail"]["task"]["priority"], "P3");
    Ok(())
}
