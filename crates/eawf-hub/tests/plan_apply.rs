//! Applying a submitted plan: one record makes the Milestone ACTIVE on the
//! branch the main checkout has checked out and files the plan's Batches
//! and Tasks, a second apply answers the receipt of the first, and a child
//! plan appends to the ACTIVE Milestone.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::index::{CurrentStatus, EntityKind};
use eawf_hub::ops::Call;
use eawf_hub::ops::plan_apply::{Applying, record};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo};
use eawf_model::domain::Receipt;
use eawf_model::rows::{MilestoneRow, TaskRow};
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, MilestoneStatus, PlanRevisionStatus, TaskStatus,
};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, EntityRow, LegacyEntity, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the main checkout has checked out.
const BRANCH: &str = "feature/parser";

/// The longest a test waits for the store lock of a stopped hub.
const PATIENCE: Duration = Duration::from_secs(20);

/// Runs git in `dir` with the user's configuration switched off and
/// returns its standard output, trimmed.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(format!("git {args:?} failed: {reason}").into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// The URN of the entity `key` of `kind`.
fn urn(kind: &str, key: &str) -> String {
    let scheme = ["eawf", "://"].concat();
    format!("{scheme}ABC/{kind}/{key}")
}

/// A managed git repository on [`BRANCH`] with the Track `TRK-CORE`, and
/// the hub serving it.
struct Fixture {
    root: TempDir,
    main: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let main = base.join("main");
        fs::create_dir_all(&main)?;
        let repo = Repo {
            main_root: main.clone(),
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
        git(&main, &["init", "--quiet", "--initial-branch=main"])?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        git(&main, &["checkout", "--quiet", "-b", BRANCH])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [("ABC".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&base.join(REGISTRY_FILE))?;
        let hub = hub(&base)?;
        let fixture = Self { root, main, hub };
        fixture
            .create(
                "track",
                "TRK-CORE",
                json!({"key": "TRK-CORE", "name": "Core"}),
            )
            .await?;
        Ok(fixture)
    }

    /// Replaces the hub with a new one, which recovers the repository.
    fn restart(self) -> Result<Self, Box<dyn Error>> {
        let Self { root, main, hub: _ } = self;
        let hub = hub(&fs::canonicalize(root.path())?)?;
        Ok(Self { root, main, hub })
    }

    /// Opens the repository, waiting while a stopped hub still holds its
    /// store.
    async fn state(&self) -> Result<Arc<RepoState>, Box<dyn Error>> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match repo_for(&self.hub, &self.main).await {
                Ok(state) => return Ok(state),
                Err(refusal) if Instant::now() > deadline => {
                    return Err(format!("{refusal:?}").into());
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }

    /// Calls `method`, which must answer `ok`.
    async fn call(&self, method: &str, mut params: Value) -> TestResult {
        params["cwd"] = json!(self.main);
        let call = Call {
            hub: Arc::clone(&self.hub),
            params,
        };
        let answer = self.hub.dispatch.call(method, call).await?;
        if answer["status"] == "ok" {
            Ok(())
        } else {
            Err(format!("{method}: {answer}").into())
        }
    }

    /// The record `entity.show` answers for `key` of `group`.
    async fn show(&self, group: &str, key: &str) -> Result<Value, Box<dyn Error>> {
        let params = json!({"cwd": self.main, "group": group, "key": key});
        let hub = Arc::clone(&self.hub);
        let call = Call { hub, params };
        let mut answer = self.hub.dispatch.call("entity.show", call).await?;
        if answer["record"].is_object() {
            Ok(answer["record"].take())
        } else {
            Err(format!("{key}: {answer}").into())
        }
    }

    /// The facts of the row `key` of `route`.
    async fn facts(&self, route: &str, key: &str) -> Result<Value, Box<dyn Error>> {
        let params = json!({"cwd": self.main, "route": route, "key": key});
        let hub = Arc::clone(&self.hub);
        let call = Call { hub, params };
        let answer = self.hub.dispatch.call("projection.read", call).await?;
        let rows = answer["rows"].as_array();
        let row = rows.and_then(|rows| rows.iter().find(|row| row["key"] == key));
        Ok(row.ok_or_else(|| format!("{key}: {answer}"))?["facts"].clone())
    }

    async fn create(&self, kind: &str, key: &str, spec: Value) -> TestResult {
        self.call(
            &format!("domain.{kind}.create"),
            json!({
                "urn": urn(kind, key),
                "expected_revision": 0,
                "idempotency_key": format!("create-{key}"),
                "actor": "operator:OP-0001",
                "spec": spec,
            }),
        )
        .await
    }

    async fn submit(&self, proposal: Value) -> TestResult {
        self.call(
            "planning.plan_revision.submit",
            json!({
                "proposal": proposal,
                "actor": "ABC-PLANNER",
                "idempotency_key": format!("submit-{}", proposal["key"]),
            }),
        )
        .await
    }

    /// Applies the plan `key` as the hub does, under one mutation guard,
    /// and returns the receipt and whether a record was written.
    async fn apply(&self, key: &str) -> Result<(Receipt, bool), Box<dyn Error>> {
        let state = self.state().await?;
        let alone = state.mutating().await;
        let before = state.read(|index| index.last_seq());
        let key = key.parse()?;
        let applying = record(&self.hub, &state, &alone, &key)
            .await
            .map_err(|stop| format!("{stop:?}"))?;
        assert_eq!(
            state.read(|index| index.last_seq()),
            before,
            "building the record writes nothing"
        );
        match applying {
            Applying::Applied(receipt) => Ok((receipt, false)),
            Applying::Write(applied) => {
                state
                    .submit(NewRecord {
                        actor: "hub".to_owned(),
                        body: Body::PlanApplied(applied),
                    })?
                    .await?;
                assert_eq!(
                    state.read(|index| index.last_seq()),
                    before.map(|seq| seq + 1),
                    "an apply is one record"
                );
                match record(&self.hub, &state, &alone, &key).await {
                    Ok(Applying::Applied(receipt)) => Ok((receipt, true)),
                    other => Err(format!("the applied plan answers {other:?}").into()),
                }
            }
        }
    }

    async fn status(&self, entity: EntityRef) -> Result<EntityStatus, Box<dyn Error>> {
        let state = self.state().await?;
        let runs = state.load_runs().await?;
        match state.read(|index| index.status(&entity, runs)) {
            Some(CurrentStatus::Known(status)) => Ok(status),
            other => Err(format!("{entity:?} has the status {other:?}").into()),
        }
    }

    async fn plan_status(&self, key: &str) -> Result<Option<PlanRevisionStatus>, Box<dyn Error>> {
        let state = self.state().await?;
        Ok(state.read(|index| index.plan(key).map(|(_, status)| status)))
    }

    async fn milestone(&self, key: &str) -> Result<MilestoneRow, Box<dyn Error>> {
        let state = self.state().await?;
        state.read(|index| match index.row(EntityKind::Milestone, key) {
            Some(EntityRow::Milestone(row)) => Ok(row.clone()),
            other => Err(format!("{key}: {other:?}").into()),
        })
    }

    async fn task(&self, key: &str) -> Result<TaskRow, Box<dyn Error>> {
        let state = self.state().await?;
        state.read(|index| match index.row(EntityKind::Task, key) {
            Some(EntityRow::Task(row)) => Ok((**row).clone()),
            other => Err(format!("{key}: {other:?}").into()),
        })
    }

    /// The Tasks of the Batch `key` in applied order.
    async fn batch_tasks(&self, key: &str) -> Result<Vec<String>, Box<dyn Error>> {
        let state = self.state().await?;
        Ok(state.read(|index| {
            index
                .batch_tasks(key)
                .iter()
                .map(ToString::to_string)
                .collect()
        }))
    }
}

fn hub(home: &Path) -> Result<Arc<Hub>, Box<dyn Error>> {
    let instance = Instance::parse("test-plan-apply")?;
    let settings = Settings::new(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: instance.clone(),
    });
    Ok(Arc::new(Hub::new(HubParts::new(
        PeerIdentity::Uid(0),
        Repos::new(settings),
        RegistryTask::load(Identity::running(instance, home.to_path_buf())),
    ))))
}

/// A proposal for MLS-0001 under TRK-CORE.
fn plan(key: &str, parent: Option<&str>, batches: &[&str], tasks: Vec<Value>) -> Value {
    let batches: Vec<Value> = batches
        .iter()
        .map(|batch| {
            json!({
                "urn": urn("batch", batch),
                "repository_ref": urn("repository", "ABC"),
                "title": format!("Deliver {batch}"),
            })
        })
        .collect();
    json!({
        "key": key,
        "author": {"principal_kind": "service", "principal_id": "ABC-PLANNER"},
        "parent_key": parent,
        "body": {
            "milestone_urn": urn("milestone", "MLS-0001"),
            "milestone": {
                "key": "MLS-0001",
                "primary_track_ref": urn("track", "TRK-CORE"),
                "title": "Ship the parser",
                "description": "Reads the new form",
                "outcome": "The parser reads the new form.",
                "appetite": "S",
                "target_date": null,
                "exclusions": [],
                "acceptance_journey": [],
            },
            "batches": batches,
            "tasks": tasks,
        },
    })
}

/// A planned Task whose one criterion names its one gate.
fn task(key: &str, batch: &str, priority: &str, depends_on: &[&str]) -> Value {
    let depends_on: Vec<String> = depends_on.iter().map(|key| urn("task", key)).collect();
    json!({
        "urn": urn("task", key),
        "batch_ref": urn("batch", batch),
        "priority": priority,
        "title": format!("Do {key}"),
        "intent": format!("The intent of {key}"),
        "effort": "M",
        "run_purpose": "implement",
        "depends_on": depends_on,
        "write_claims": ["src/parser/", "tests/parser.rs"],
        "gates": [{"id": "G-01", "argv": ["just", "test"]}],
        "criteria": [{
            "id": "c1",
            "text": "it parses",
            "kind": "behavioral",
            "acceptance_style": "binary",
            "evidence_kind": "deterministic",
            "gate_ids": ["G-01"],
            "waiver_reason": null,
            "quality_dimension": "reliability",
            "measurable_signal": "the gate exits zero",
            "response": null,
            "oracle_tier": null,
            "accepted_risk_decision_ref": null,
        }],
    })
}

/// Two Batches, not in key order, with three Tasks.
fn first_plan() -> Value {
    plan(
        "PRV-0001",
        None,
        &["BAT-0002", "BAT-0001"],
        vec![
            task("ABC-0003", "BAT-0002", "P2", &["ABC-0002"]),
            task("ABC-0002", "BAT-0002", "P1", &[]),
            task("ABC-0001", "BAT-0001", "P1", &["ABC-0003"]),
        ],
    )
}

fn milestone_ref() -> Result<EntityRef, Box<dyn Error>> {
    Ok(EntityRef::Milestone("MLS-0001".parse()?))
}

fn task_ref(key: &str) -> Result<EntityRef, Box<dyn Error>> {
    Ok(EntityRef::Task(key.parse()?))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_activates_a_new_milestone_with_its_batches_and_tasks() -> TestResult {
    let fixture = Fixture::new().await?;
    let head = git(&fixture.main, &["rev-parse", "HEAD"])?;
    fixture.submit(first_plan()).await?;
    let (receipt, written) = fixture.apply("PRV-0001").await?;
    assert!(written);
    assert_eq!(receipt.entity_ref, "PRV-0001");
    assert_eq!(receipt.operation, "planning.plan_revision.apply");

    let row = fixture.milestone("MLS-0001").await?;
    assert_eq!(row.branch.as_deref(), Some(BRANCH));
    assert_eq!(
        row.base.as_ref().map(|base| base.as_str()),
        Some(head.as_str())
    );
    assert_eq!(row.track.as_str(), "TRK-CORE");
    assert_eq!(row.title, "Ship the parser");
    assert_eq!(
        fixture.status(milestone_ref()?).await?,
        EntityStatus::Milestone(MilestoneStatus::Active)
    );
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied)
    );

    let state = fixture.state().await?;
    let batches: Vec<String> = state.read(|index| {
        index
            .milestone_batches("MLS-0001")
            .iter()
            .map(ToString::to_string)
            .collect()
    });
    assert_eq!(batches, ["BAT-0002", "BAT-0001"], "plan order");
    for batch in ["BAT-0001", "BAT-0002"] {
        assert_eq!(
            fixture.status(EntityRef::Batch(batch.parse()?)).await?,
            EntityStatus::Batch(BatchStatus::Planned)
        );
        let title = state.read(|index| match index.row(EntityKind::Batch, batch) {
            Some(EntityRow::Batch(row)) => row.title.clone(),
            _ => None,
        });
        assert_eq!(title, Some(format!("Deliver {batch}")));
    }
    assert_eq!(
        fixture.batch_tasks("BAT-0002").await?,
        ["ABC-0002", "ABC-0003"],
        "by priority"
    );

    let row = fixture.task("ABC-0003").await?;
    assert_eq!(row.status, TaskStatus::Planned);
    assert_eq!(row.title, "Do ABC-0003");
    assert_eq!(
        row.batch.as_ref().map(|batch| batch.as_str()),
        Some("BAT-0002")
    );
    assert_eq!(row.depends_on, ["ABC-0002".parse()?]);
    assert_eq!(row.gates[0].argv.as_slice(), ["just", "test"]);
    assert_eq!(row.criteria[0].gate_ids, ["G-01"]);
    assert_eq!(row.write_claims[0].as_str(), "src/parser/");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_adopts_a_planned_milestone_and_promotes_a_draft_task() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .create(
            "milestone",
            "MLS-0001",
            json!({"key": "MLS-0001", "track": "TRK-CORE", "title": "old", "description": "old"}),
        )
        .await?;
    fixture
        .create(
            "task",
            "ABC-0002",
            json!({"key": "ABC-0002", "title": "old", "intent": "old"}),
        )
        .await?;
    fixture.submit(first_plan()).await?;
    fixture.apply("PRV-0001").await?;

    assert_eq!(
        fixture.milestone("MLS-0001").await?.title,
        "Ship the parser"
    );
    assert_eq!(
        fixture.status(milestone_ref()?).await?,
        EntityStatus::Milestone(MilestoneStatus::Active)
    );
    let row = fixture.task("ABC-0002").await?;
    assert_eq!(row.title, "Do ABC-0002");
    assert_eq!(row.intent, "The intent of ABC-0002");
    assert_eq!(
        fixture.status(task_ref("ABC-0002")?).await?,
        EntityStatus::Task(TaskStatus::Planned)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_adopts_an_imported_milestone_and_draft_task() -> TestResult {
    let fixture = Fixture::new().await?;
    let state = fixture.state().await?;
    for (collection, key, status) in [
        ("milestone", "MLS-0001", "PLANNED"),
        ("task", "ABC-0002", "DRAFT"),
    ] {
        let body = Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row: json!({"status": status}),
        });
        let actor = "importer".to_owned();
        state.submit(NewRecord { actor, body })?.await?;
    }
    fixture.submit(first_plan()).await?;
    fixture.apply("PRV-0001").await?;
    assert_eq!(
        fixture.status(milestone_ref()?).await?,
        EntityStatus::Milestone(MilestoneStatus::Active)
    );
    assert_eq!(
        fixture.status(task_ref("ABC-0002")?).await?,
        EntityStatus::Task(TaskStatus::Planned)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_twice_answers_the_first_receipt_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let (first, written) = fixture.apply("PRV-0001").await?;
    assert!(written);

    // A branch no plan could be applied on no longer matters.
    git(&fixture.main, &["checkout", "--quiet", "main"])?;
    let (again, written) = fixture.apply("PRV-0001").await?;
    assert!(!written);
    assert_eq!(again, first);

    let fixture = fixture.restart()?;
    let (again, written) = fixture.apply("PRV-0001").await?;
    assert!(!written);
    assert_eq!(again, first, "the receipt survives a restart");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_of_a_child_appends_cancels_and_supersedes_its_parent() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture.apply("PRV-0001").await?;
    let before = fixture.milestone("MLS-0001").await?;

    // The Milestone keeps the branch it was activated on, whatever the main
    // checkout has checked out by now.
    git(&fixture.main, &["checkout", "--quiet", "--detach"])?;
    let mut child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P1", &["ABC-0002"])],
    );
    child["body"]["milestone"]["title"] = json!("another title");
    child["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);
    fixture.submit(child).await?;
    let (receipt, written) = fixture.apply("PRV-0002").await?;
    assert!(written);
    assert_eq!(receipt.entity_ref, "PRV-0002");

    assert_eq!(fixture.milestone("MLS-0001").await?, before);
    assert_eq!(
        fixture.status(milestone_ref()?).await?,
        EntityStatus::Milestone(MilestoneStatus::Active)
    );
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    assert_eq!(
        fixture.plan_status("PRV-0002").await?,
        Some(PlanRevisionStatus::Applied)
    );
    for (key, expected) in [
        ("ABC-0001", TaskStatus::Cancelled),
        ("ABC-0002", TaskStatus::Planned),
        ("ABC-0003", TaskStatus::Planned),
        ("ABC-0004", TaskStatus::Planned),
    ] {
        assert_eq!(
            fixture.status(task_ref(key)?).await?,
            EntityStatus::Task(expected),
            "{key}"
        );
    }
    let state = fixture.state().await?;
    let batches: Vec<String> = state.read(|index| {
        index
            .milestone_batches("MLS-0001")
            .iter()
            .map(ToString::to_string)
            .collect()
    });
    assert_eq!(batches, ["BAT-0002", "BAT-0001", "BAT-0003"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_takes_a_child_that_repairs_a_plan_never_applied_as_a_first_plan() -> TestResult
{
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let mut repair = first_plan();
    repair["key"] = json!("PRV-0002");
    repair["parent_key"] = json!("PRV-0001");
    // The dropped Task was never filed, so nothing is cancelled. Its Batch
    // goes with it.
    repair["body"]["batches"]
        .as_array_mut()
        .ok_or("batches")?
        .truncate(1);
    repair["body"]["tasks"]
        .as_array_mut()
        .ok_or("tasks")?
        .truncate(2);
    repair["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);
    fixture.submit(repair).await?;
    fixture.apply("PRV-0002").await?;

    assert_eq!(
        fixture.milestone("MLS-0001").await?.branch.as_deref(),
        Some(BRANCH)
    );
    assert_eq!(
        fixture.batch_tasks("BAT-0002").await?,
        ["ABC-0002", "ABC-0003"]
    );
    assert!(fixture.batch_tasks("BAT-0001").await?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_lets_the_reads_answer_what_the_applied_plans_state() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut first = first_plan();
    first["body"]["milestone"]["target_date"] = json!("2027-03-01");
    // ABC-0002 has a second criterion, of another kind.
    let criteria = &mut first["body"]["tasks"][1]["criteria"];
    let mut second = criteria[0].clone();
    second["id"] = json!("c2");
    second["kind"] = json!("structural");
    criteria.as_array_mut().ok_or("criteria")?.push(second);
    fixture.submit(first).await?;
    fixture.apply("PRV-0001").await?;
    // The child replaces its parent, whose Tasks still are what it stated.
    let child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P0", &[])],
    );
    fixture.submit(child).await?;
    fixture.apply("PRV-0002").await?;
    // A plan that is not applied states nothing.
    let mut open = plan("PRV-0003", Some("PRV-0002"), &["BAT-0004"], Vec::new());
    open["body"]["tasks"] = json!([task("ABC-0005", "BAT-0004", "P0", &[])]);
    fixture.submit(open).await?;
    fixture
        .create(
            "task",
            "ABC-0006",
            json!({
                "key": "ABC-0006", "title": "t", "intent": "i",
                "criteria": [{"id": "c1", "text": "it works"}],
            }),
        )
        .await?;

    // A restarted hub reads the same from the log.
    let fixture = fixture.restart()?;
    fixture.state().await?;

    let milestone = fixture.show("milestone", "MLS-0001").await?;
    assert_eq!(
        milestone["detail"]["milestone"]["batches"],
        json!(["BAT-0002", "BAT-0001", "BAT-0003"]),
        "plan order: {milestone}"
    );
    for (key, batch, priority) in [
        ("ABC-0001", json!("BAT-0001"), json!("P1")),
        ("ABC-0003", json!("BAT-0002"), json!("P2")),
        ("ABC-0004", json!("BAT-0003"), json!("P0")),
        ("ABC-0006", json!(null), json!(null)),
    ] {
        let shown = fixture.show("task", key).await?;
        assert_eq!(shown["detail"]["task"]["priority"], priority, "{shown}");
        assert_eq!(shown["parent"], batch, "{shown}");
        let facts = fixture.facts("task.detail", key).await?;
        assert_eq!(facts["priority"], priority, "{facts}");
    }

    let facts = fixture.facts("task.detail", "ABC-0002").await?;
    assert_eq!(
        facts["criterion.1"],
        "c1 \u{b7} behavioral \u{b7} gates G-01 \u{b7} it parses"
    );
    assert_eq!(
        facts["criterion.2"],
        "c2 \u{b7} structural \u{b7} gates G-01 \u{b7} it parses"
    );
    let facts = fixture.facts("batch.detail", "BAT-0003").await?;
    assert_eq!(facts["target_branch"], BRANCH, "{facts}");
    assert_eq!(facts["repository"], "ABC", "{facts}");
    // One made by hand is of the same repository, and has no branch yet.
    fixture
        .create(
            "milestone",
            "MLS-0002",
            json!({"key": "MLS-0002", "track": "TRK-CORE", "title": "t", "description": "d"}),
        )
        .await?;
    let spec = json!({"key": "BAT-0009", "milestone": "MLS-0002"});
    fixture.create("batch", "BAT-0009", spec).await?;
    let facts = fixture.facts("batch.detail", "BAT-0009").await?;
    assert_eq!(facts["repository"], "ABC", "{facts}");
    assert_eq!(facts["target_branch"], json!(null), "{facts}");
    let facts = fixture.facts("milestone.acceptance", "MLS-0001").await?;
    assert_eq!(facts["target_date"], "2027-03-01", "{facts}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_apply_keeps_what_an_adopted_milestone_has_and_the_plan_does_not_state() -> TestResult
{
    for (stated, shown) in [
        (json!(null), "2026-11-05"),
        (json!("2027-03-01"), "2027-03-01"),
    ] {
        let fixture = Fixture::new().await?;
        let state = fixture.state().await?;
        let under = json!({"milestone": "MLS-0001"});
        for (collection, key, row) in [
            (
                "milestone",
                "MLS-0001",
                json!({
                    "status": "PLANNED", "target_date": "2026-11-05",
                    "converted": {"batches": ["BAT-0009", "BAT-0007"]},
                }),
            ),
            (
                "batch",
                "BAT-0007",
                json!({"status": "CANCELLED", "converted": under}),
            ),
            (
                "batch",
                "BAT-0009",
                json!({"status": "CANCELLED", "converted": under}),
            ),
        ] {
            let body = Body::LegacyEntity(LegacyEntity {
                collection: collection.to_owned(),
                key: key.to_owned(),
                row,
            });
            let actor = "importer".to_owned();
            state.submit(NewRecord { actor, body })?.await?;
        }
        drop(state);
        let date = async |fixture: &Fixture| -> Result<Value, Box<dyn Error>> {
            let mut facts = fixture.facts("milestone.acceptance", "MLS-0001").await?;
            Ok(facts["target_date"].take())
        };

        let mut first = first_plan();
        first["body"]["milestone"]["target_date"] = stated;
        fixture.submit(first).await?;
        fixture.apply("PRV-0001").await?;
        assert_eq!(date(&fixture).await?, shown);

        // A child leaves the Milestone as it is, its date too.
        let mut child = plan(
            "PRV-0002",
            Some("PRV-0001"),
            &["BAT-0003"],
            vec![task("ABC-0004", "BAT-0003", "P1", &[])],
        );
        child["body"]["milestone"]["target_date"] = json!("2028-01-01");
        fixture.submit(child).await?;
        fixture.apply("PRV-0002").await?;

        let fixture = fixture.restart()?;
        fixture.state().await?;
        assert_eq!(date(&fixture).await?, shown);
        let milestone = fixture.show("milestone", "MLS-0001").await?;
        assert_eq!(
            milestone["detail"]["milestone"]["batches"],
            json!(["BAT-0009", "BAT-0007", "BAT-0002", "BAT-0001", "BAT-0003"])
        );
    }
    Ok(())
}
