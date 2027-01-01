//! What keeps a plan from being submitted or applied: each refusal names
//! its code and key, writes nothing and leaves a submitted plan VALIDATED.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::ops::Call;
use eawf_hub::ops::domain::Stop;
use eawf_hub::ops::plan_apply::{Applying, record};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo};
use eawf_model::error::ErrorCode;
use eawf_model::status::{PlanRevisionStatus, TaskStatus};
use eawf_store::log::{NewRecord, STATE_BODY_CAP};
use eawf_store::record::{
    Body, LegacyEntity, PlanSubmitted, RequestStamp, TaskStatusSet, WriterInfo,
};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The code and the key of each refusal of an answer, in order.
type Refusals = Vec<(ErrorCode, String)>;

/// Runs git in `dir` with the user's configuration switched off.
fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        let reason = String::from_utf8_lossy(&output.stderr).into_owned();
        Err(format!("git {args:?} failed: {reason}").into())
    }
}

/// The URN of the entity `key` of `kind`.
fn urn(kind: &str, key: &str) -> String {
    let scheme = ["eawf", "://"].concat();
    format!("{scheme}ABC/{kind}/{key}")
}

/// A managed git repository on a feature branch with the ACTIVE Track
/// `TRK-CORE`, and the hub serving it.
struct Fixture {
    _root: TempDir,
    repo: Repo,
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
        fs::write(repo.config(), config(""))?;
        git(&main, &["init", "--quiet", "--initial-branch=main"])?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        git(&main, &["checkout", "--quiet", "-b", "feature/parser"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main,
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [("ABC".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&base.join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-refusals")?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        });
        let hub = Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(settings),
            RegistryTask::load(Identity::running(instance, base)),
        )));
        let fixture = Self {
            _root: root,
            repo,
            hub,
        };
        fixture.track("TRK-CORE").await?;
        Ok(fixture)
    }

    fn main(&self) -> &PathBuf {
        &self.repo.main_root
    }

    async fn state(&self) -> Result<Arc<RepoState>, Box<dyn Error>> {
        repo_for(&self.hub, self.main())
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    async fn last_seq(&self) -> Result<Option<u64>, Box<dyn Error>> {
        Ok(self.state().await?.read(|index| index.last_seq()))
    }

    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main());
        let call = Call {
            hub: Arc::clone(&self.hub),
            params,
        };
        Ok(self.hub.dispatch.call(method, call).await?)
    }

    async fn create(&self, kind: &str, key: &str, spec: Value) -> TestResult {
        let answer = self
            .call(
                &format!("domain.{kind}.create"),
                json!({
                    "urn": urn(kind, key),
                    "expected_revision": 0,
                    "idempotency_key": format!("create-{key}"),
                    "actor": "operator:OP-0001",
                    "spec": spec,
                }),
            )
            .await?;
        ok(&answer)
    }

    async fn track(&self, key: &str) -> TestResult {
        self.create("track", key, json!({"key": key, "name": key}))
            .await
    }

    async fn submission(&self, proposal: &Value, dry_run: bool) -> Result<Value, Box<dyn Error>> {
        self.call(
            "planning.plan_revision.submit",
            json!({
                "proposal": proposal,
                "actor": "ABC-PLANNER",
                "idempotency_key": format!("submit-{}", proposal["key"]),
                "dry_run": dry_run,
            }),
        )
        .await
    }

    /// Files `proposal`, which must pass.
    async fn submit(&self, proposal: &Value) -> TestResult {
        ok(&self.submission(proposal, false).await?)
    }

    /// The refusals of a submit of `proposal` and of its dry run, which
    /// must be the same and write nothing.
    async fn submit_refusals(&self, proposal: &Value) -> Result<Refusals, Box<dyn Error>> {
        let before = self.last_seq().await?;
        let dry = refusals(&self.submission(proposal, true).await?)?;
        let real = refusals(&self.submission(proposal, false).await?)?;
        assert_eq!(dry, real);
        assert_eq!(self.last_seq().await?, before, "a refusal writes nothing");
        Ok(real)
    }

    async fn apply(&self, key: &str) -> Result<Applying, Stop> {
        let internal = |error: &dyn std::fmt::Debug| Stop::Internal(format!("{error:?}"));
        let state = self.state().await.map_err(|error| internal(&error))?;
        let alone = state.mutating().await;
        let key = key.parse().map_err(|error| internal(&error))?;
        record(&self.hub, &state, &alone, &key).await
    }

    /// Applies the plan `key`, which must pass.
    async fn applied(&self, key: &str) -> TestResult {
        match self.apply(key).await {
            Ok(Applying::Write(applied)) => self.commit(Body::PlanApplied(applied)).await,
            other => Err(format!("{key}: {other:?}").into()),
        }
    }

    /// The refusals of an apply of the plan `key`, which must write nothing
    /// and leave the plan VALIDATED.
    async fn apply_refusals(&self, key: &str) -> Result<Refusals, Box<dyn Error>> {
        let before = self.last_seq().await?;
        let found = match self.apply(key).await {
            Err(Stop::Refused(errors)) => errors
                .into_iter()
                .map(|error| (error.code, error.entity_ref.unwrap_or_default()))
                .collect(),
            other => return Err(format!("{key}: {other:?}").into()),
        };
        assert_eq!(self.last_seq().await?, before, "a refusal writes nothing");
        assert_eq!(
            self.plan_status(key).await?,
            Some(PlanRevisionStatus::Validated)
        );
        Ok(found)
    }

    async fn plan_status(&self, key: &str) -> Result<Option<PlanRevisionStatus>, Box<dyn Error>> {
        let state = self.state().await?;
        Ok(state.read(|index| index.plan(key).map(|(_, status)| status)))
    }

    async fn commit(&self, body: Body) -> TestResult {
        let state = self.state().await?;
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body,
            })?
            .await?;
        Ok(())
    }

    /// Files the QUEUED Run `run` of ABC-0002, stamped with `operation` and
    /// `key`, by which the hub tells a reviewer Run from a worker's.
    async fn start_run(&self, run: &str, operation: &str, key: &str) -> TestResult {
        let created = json!({
            "request": RequestStamp::new(operation, key, &Value::Null)?,
            "entity": {"kind": "run", "row": {
                "key": run,
                "task_key": "ABC-0002",
                "job_key": null,
                "status": "QUEUED",
                "exit_class": null,
                "salvaged": false,
                "retry_of": null,
                "interrupted_cause": null,
                "worktree_disposition": null,
            }},
        });
        self.commit(Body::EntityCreated(serde_json::from_value(created)?))
            .await
    }

    async fn move_run(&self, run: &str, status: &str) -> TestResult {
        let moved = json!({"run": run, "status": status});
        self.commit(Body::RunStatus(serde_json::from_value(moved)?))
            .await
    }

    async fn move_task(&self, key: &str, status: TaskStatus) -> TestResult {
        self.commit(Body::TaskStatus(TaskStatusSet {
            task: key.parse()?,
            status,
            request: None,
        }))
        .await
    }
}

/// The repository settings, with the lines `more` at their end.
fn config(more: &str) -> String {
    format!("schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n{more}")
}

fn ok(answer: &Value) -> TestResult {
    if answer["status"] == "ok" {
        Ok(())
    } else {
        Err(format!("not ok: {answer}").into())
    }
}

fn refusals(answer: &Value) -> Result<Refusals, Box<dyn Error>> {
    assert_eq!(answer["status"], "refused", "{answer}");
    answer["errors"]
        .as_array()
        .ok_or("errors")?
        .iter()
        .map(|error| {
            let code = serde_json::from_value(error["code"].clone())?;
            Ok((code, error["entity_ref"].as_str().unwrap_or("").to_owned()))
        })
        .collect()
}

fn guard(key: &str) -> Refusals {
    vec![(ErrorCode::TransitionGuardFailed, key.to_owned())]
}

fn schema(key: &str) -> Refusals {
    vec![(ErrorCode::SchemaValidationFailed, key.to_owned())]
}

/// A proposal for MLS-0001 under TRK-CORE.
fn plan(key: &str, parent: Option<&str>, batches: &[&str], tasks: Vec<Value>) -> Value {
    let batches: Vec<Value> = batches
        .iter()
        .map(|batch| {
            json!({
                "urn": urn("batch", batch),
                "repository_ref": urn("repository", "ABC"),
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
                "description": null,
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
fn task(key: &str, batch: &str, depends_on: &[&str]) -> Value {
    let depends_on: Vec<String> = depends_on.iter().map(|key| urn("task", key)).collect();
    json!({
        "urn": urn("task", key),
        "batch_ref": urn("batch", batch),
        "priority": "P1",
        "intent": "i",
        "run_purpose": null,
        "depends_on": depends_on,
        "write_claims": ["src/"],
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

/// Two Batches, the second Task depending on the first Batch's.
fn first_plan() -> Value {
    plan(
        "PRV-0001",
        None,
        &["BAT-0001", "BAT-0002"],
        vec![
            task("ABC-0001", "BAT-0001", &[]),
            task("ABC-0002", "BAT-0002", &["ABC-0001"]),
        ],
    )
}

/// A child of the first plan that appends BAT-0003 with ABC-0003.
fn child_plan() -> Value {
    plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0003", "BAT-0003", &[])],
    )
}

/// `plan` with the Task `key` dropped.
fn dropping(mut plan: Value, key: &str) -> Value {
    plan["body"]["dropped_tasks"] = json!([{"task_ref": urn("task", key), "reason": "not needed"}]);
    plan
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_malformed_value_name_the_task_and_the_value() -> TestResult {
    let fixture = Fixture::new().await?;
    let changed = |change: &dyn Fn(&mut Value)| {
        let mut plan = first_plan();
        change(&mut plan["body"]["tasks"][0]);
        plan
    };
    for id in ["CR-1018", "c", "c1x", ""] {
        let plan = changed(&|task| task["criteria"][0]["id"] = json!(id));
        assert_eq!(
            fixture.submit_refusals(&plan).await?,
            schema(&format!("ABC-0001/{id}")),
            "{id}"
        );
    }
    let plan = changed(&|task| task["gates"][0]["argv"] = json!([]));
    assert_eq!(
        fixture.submit_refusals(&plan).await?,
        schema("ABC-0001/G-01")
    );
    for claim in ["", "/etc/passwd", "../other", "src\\main.rs"] {
        let plan = changed(&|task| task["write_claims"] = json!([claim]));
        assert_eq!(
            fixture.submit_refusals(&plan).await?,
            schema("ABC-0001"),
            "{claim}"
        );
    }
    let mut plan = first_plan();
    plan["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
    assert_eq!(fixture.submit_refusals(&plan).await?, schema("MLS-0001"));
    let mut plan = first_plan();
    plan["body"]["milestone"]["primary_track_ref"] = json!(urn("milestone", "MLS-0002"));
    assert_eq!(
        fixture.submit_refusals(&plan).await?,
        schema(&urn("milestone", "MLS-0002"))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_criterion_id_used_twice_in_a_task() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut plan = first_plan();
    let criteria = &mut plan["body"]["tasks"][0]["criteria"];
    let first = criteria[0].clone();
    let mut second = first.clone();
    second["text"] = json!("it prints");
    *criteria = json!([first, second, first]);
    assert_eq!(fixture.submit_refusals(&plan).await?, schema("ABC-0001/c1"));
    plan["body"]["tasks"][0]["criteria"][1]["id"] = json!("c2");
    plan["body"]["tasks"][0]["criteria"][2]["id"] = json!("c3");
    fixture.submit(&plan).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_waived_gate_at_the_submit_and_of_a_stored_plan_at_the_apply()
-> TestResult {
    let fixture = Fixture::new().await?;
    let mut waived = first_plan();
    waived["body"]["tasks"][0]["criteria"][0]["waiver_reason"] = json!("no device");
    let key = waived["body"]["tasks"][0]["urn"]
        .as_str()
        .and_then(|urn| urn.rsplit('/').next())
        .ok_or("a Task key")?
        .to_owned();
    let refused = schema(&format!("{key}/c1"));
    assert_eq!(fixture.submit_refusals(&waived).await?, refused);

    // An earlier pre-release took such a plan, which is still read.
    let proposal = serde_json::from_value(waived)?;
    fixture
        .commit(Body::PlanSubmitted(PlanSubmitted {
            request: RequestStamp::new("submit", "earlier", &json!({}))?,
            status: PlanRevisionStatus::Validated,
            proposal: Box::new(proposal),
        }))
        .await?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, refused);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_gate_id_used_twice_in_a_task() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut plan = first_plan();
    plan["body"]["tasks"][0]["gates"] = json!([
        {"id": "G-01", "argv": ["just", "test"]},
        {"id": "G-01", "argv": ["just", "clippy"]},
    ]);
    assert_eq!(
        fixture.submit_refusals(&plan).await?,
        schema("ABC-0001/G-01")
    );
    plan["body"]["tasks"][0]["gates"][1]["id"] = json!("G-02");
    fixture.submit(&plan).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_claim_inside_the_folders_of_git_and_eawf() -> TestResult {
    let fixture = Fixture::new().await?;
    let ea = Repo::EA_DIR_REL;
    let claims = [
        ".git".to_owned(),
        ".git/hooks/pre-commit".to_owned(),
        "./.GIT/config".to_owned(),
        ea.to_owned(),
        ea.trim_end_matches('/').to_uppercase(),
        Repo::CONFIG_REL.to_owned(),
    ];
    for claim in claims {
        let mut plan = first_plan();
        plan["body"]["tasks"][0]["write_claims"] = json!([claim]);
        assert_eq!(
            fixture.submit_refusals(&plan).await?,
            guard("ABC-0001"),
            "{claim}"
        );
    }
    // A name that only begins like one of them is the repository's own.
    let mut plan = first_plan();
    plan["body"]["tasks"][0]["write_claims"] = json!([".github/", ".gitignore"]);
    fixture.submit(&plan).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_claim_that_is_no_plain_path_in_normal_form() -> TestResult {
    let fixture = Fixture::new().await?;
    let claiming = |claim: &str| {
        let mut plan = first_plan();
        plan["body"]["tasks"][0]["write_claims"] = json!([claim]);
        plan
    };
    for claim in [".", "./", "src/..", "src/*.rs", "src/**", "src/a?.rs"] {
        assert_eq!(
            fixture.submit_refusals(&claiming(claim)).await?,
            schema("ABC-0001"),
            "{claim}"
        );
    }
    for (claim, normal) in [
        ("./src/a", "src/a"),
        ("src//a", "src/a"),
        ("src/../a", "a"),
        ("src/./a/", "src/a/"),
        ("src/a//", "src/a/"),
    ] {
        assert_eq!(
            fixture.submit_refusals(&claiming(claim)).await?,
            schema("ABC-0001"),
            "{claim}"
        );
        let answer = fixture.submission(&claiming(claim), true).await?;
        let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
        assert!(message.contains(&format!("{normal:?}")), "{message}");
    }
    for claim in [
        "vendor/lib/.git",
        "vendor/.Git/config",
        "src/../.git/config",
    ] {
        assert_eq!(
            fixture.submit_refusals(&claiming(claim)).await?,
            guard("ABC-0001"),
            "{claim}"
        );
    }
    // Real file names have brackets.
    fixture.submit(&claiming("pages/[id].tsx")).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_urn_of_another_project() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let scheme = ["eawf", "://"].concat();
    let other = |kind: &str, key: &str| format!("{scheme}XYZ/{kind}/{key}");
    let changed = |path: &str, value: Value| {
        let mut plan = dropping(child_plan(), "ABC-0002");
        plan["body"]["new_surfaces"] =
            json!([{"surface_id": "s", "kind": "gate", "producer_ref": null}]);
        plan["body"]["milestone"]["contributing_track_refs"] = json!([]);
        plan["body"]["milestone"]["required_batch_refs"] = json!([]);
        *plan
            .pointer_mut(&format!("/body/{path}"))
            .ok_or_else(|| path.to_owned())? = value;
        Ok::<Value, String>(plan)
    };
    let track = other("track", "TRK-CORE");
    let batch = other("batch", "BAT-0003");
    let task = other("task", "XYZ-0002");
    let cases = [
        ("milestone_urn", other("milestone", "MLS-0001"), false),
        ("milestone/primary_track_ref", track.clone(), false),
        ("milestone/contributing_track_refs", track, true),
        ("milestone/required_batch_refs", batch.clone(), true),
        ("batches/0/urn", batch.clone(), false),
        (
            "batches/0/repository_ref",
            other("repository", "XYZ"),
            false,
        ),
        ("tasks/0/urn", task.clone(), false),
        ("tasks/0/batch_ref", batch, false),
        ("tasks/0/depends_on", task.clone(), true),
        ("dropped_tasks/0/task_ref", task.clone(), false),
        ("new_surfaces/0/producer_ref", task.clone(), false),
    ];
    for (path, urn, list) in cases {
        let value = if list { json!([urn]) } else { json!(urn) };
        assert_eq!(
            fixture.submit_refusals(&changed(path, value)?).await?,
            schema(&urn),
            "{path}"
        );
    }
    // Each of the three slots of the long form must be ABC.
    for slots in ["XYZ/ABC/ABC", "ABC/XYZ/ABC", "ABC/ABC/XYZ"] {
        let code = slots.split('/').nth(1).unwrap_or_default();
        for (path, entity, list) in [
            ("milestone_urn", "milestone/MLS-0001".to_owned(), false),
            (
                "milestone/primary_track_ref",
                "track/TRK-CORE".to_owned(),
                false,
            ),
            ("batches/0/urn", "batch/BAT-0003".to_owned(), false),
            ("tasks/0/batch_ref", "batch/BAT-0003".to_owned(), false),
            ("tasks/0/urn", format!("task/{code}-0003"), false),
            ("tasks/0/depends_on", format!("task/{code}-0001"), true),
            (
                "dropped_tasks/0/task_ref",
                format!("task/{code}-0002"),
                false,
            ),
        ] {
            let urn = format!("{scheme}{slots}/{entity}");
            let value = if list { json!([urn]) } else { json!(urn) };
            assert_eq!(
                fixture.submit_refusals(&changed(path, value)?).await?,
                schema(&urn),
                "{path}"
            );
        }
    }
    for reference in [
        "http://ABC/x/ABC",
        &format!("{scheme}ABC/repository/XYZ/ABC"),
    ] {
        assert_eq!(
            fixture
                .submit_refusals(&changed("batches/0/repository_ref", json!(reference))?)
                .await?,
            schema(reference)
        );
    }
    // One URN used twice is named once.
    let mut twice = changed("tasks/0/depends_on", json!([task]))?;
    twice["body"]["dropped_tasks"][0]["task_ref"] = json!(task);
    assert_eq!(fixture.submit_refusals(&twice).await?, schema(&task));
    // The five-slot spelling of an entity of ABC is one of ABC.
    let spelled = format!("{scheme}ABC/ABC/ABC/batch/BAT-0003");
    fixture
        .submit(&changed("tasks/0/batch_ref", json!(spelled))?)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_plan_or_batch_with_nothing_to_do() -> TestResult {
    let fixture = Fixture::new().await?;
    let empty = plan("PRV-0001", None, &[], vec![]);
    assert_eq!(fixture.submit_refusals(&empty).await?, schema("PRV-0001"));
    let mut idle = first_plan();
    idle["body"]["tasks"][1]["batch_ref"] = json!(urn("batch", "BAT-0001"));
    assert_eq!(fixture.submit_refusals(&idle).await?, schema("BAT-0002"));
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let mut idle = child_plan();
    idle["body"]["tasks"] = json!([]);
    assert_eq!(fixture.submit_refusals(&idle).await?, schema("BAT-0003"));
    // A child that changes nothing would only replace its parent.
    let same = plan("PRV-0002", Some("PRV-0001"), &[], vec![]);
    assert_eq!(fixture.submit_refusals(&same).await?, schema("PRV-0002"));
    // A child may do nothing but drop Tasks.
    let only = plan("PRV-0002", Some("PRV-0001"), &[], vec![]);
    fixture.submit(&dropping(only, "ABC-0002")).await?;
    fixture.applied("PRV-0002").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_key_in_use() -> TestResult {
    let fixture = Fixture::new().await?;
    let other = json!({"key": "MLS-0009", "track": "TRK-CORE", "title": "m", "description": "d"});
    fixture.create("milestone", "MLS-0009", other).await?;
    // The keys are free at the submit and taken before the apply.
    fixture.submit(&first_plan()).await?;
    let batch = json!({"key": "BAT-0001", "milestone": "MLS-0009"});
    fixture.create("batch", "BAT-0001", batch).await?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("BAT-0001"));
    let draft = json!({"key": "ABC-0002", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0002", draft).await?;
    fixture.move_task("ABC-0002", TaskStatus::Dropped).await?;
    assert_eq!(
        fixture.apply_refusals("PRV-0001").await?,
        [guard("BAT-0001"), guard("ABC-0002")].concat()
    );

    // A plan that uses one key twice.
    let mut twice = first_plan();
    twice["key"] = json!("PRV-0003");
    twice["body"]["batches"][0]["urn"] = json!(urn("batch", "BAT-0002"));
    twice["body"]["tasks"][0] = task("ABC-0005", "BAT-0002", &[]);
    twice["body"]["tasks"][1] = task("ABC-0005", "BAT-0002", &[]);
    assert_eq!(
        fixture.submit_refusals(&twice).await?,
        [guard("BAT-0002"), guard("ABC-0005")].concat()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_an_unknown_and_a_retired_track() -> TestResult {
    let fixture = Fixture::new().await?;
    let on = |track: &str| {
        let mut plan = first_plan();
        plan["body"]["milestone"]["primary_track_ref"] = json!(urn("track", track));
        plan
    };
    assert_eq!(
        fixture.submit_refusals(&on("TRK-NONE")).await?,
        guard("TRK-NONE")
    );
    fixture.track("TRK-OLD").await?;
    fixture.submit(&on("TRK-OLD")).await?;
    let retired = fixture
        .call(
            "domain.transition.apply",
            json!({
                "entity": {"kind": "track", "key": "TRK-OLD"},
                "to": "RETIRED",
                "expected_revision": 1,
                "idempotency_key": "retire",
            }),
        )
        .await?;
    ok(&retired)?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("TRK-OLD"));
    let mut contributing = first_plan();
    contributing["key"] = json!("PRV-0002");
    contributing["body"]["milestone"]["contributing_track_refs"] = json!([urn("track", "TRK-OLD")]);
    assert_eq!(
        fixture.submit_refusals(&contributing).await?,
        guard("TRK-OLD")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_dependency_that_cannot_be_met() -> TestResult {
    let fixture = Fixture::new().await?;
    let with = |first: &[&str], second: &[&str]| {
        plan(
            "PRV-0001",
            None,
            &["BAT-0001", "BAT-0002"],
            vec![
                task("ABC-0001", "BAT-0001", first),
                task("ABC-0002", "BAT-0001", second),
                task("ABC-0003", "BAT-0002", &[]),
            ],
        )
    };
    let itself = with(&["ABC-0001"], &[]);
    assert_eq!(fixture.submit_refusals(&itself).await?, guard("ABC-0001"));
    let cycle = with(&["ABC-0002"], &["ABC-0001"]);
    assert_eq!(fixture.submit_refusals(&cycle).await?, guard("ABC-0001"));
    let answer = fixture.submission(&cycle, true).await?;
    let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.ends_with("ABC-0001 -> ABC-0002 -> ABC-0001"),
        "{message}"
    );

    let later = with(&["ABC-0003"], &[]);
    assert_eq!(fixture.submit_refusals(&later).await?, guard("ABC-0001"));
    let unknown = with(&[], &["ABC-0099"]);
    assert_eq!(fixture.submit_refusals(&unknown).await?, guard("ABC-0002"));

    // A filed Task the plan does not name will do, unless it is dead.
    let draft = json!({"key": "ABC-0099", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0099", draft).await?;
    fixture.submit(&unknown).await?;
    fixture.move_task("ABC-0099", TaskStatus::Dropped).await?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("ABC-0002"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_promoted_draft_an_earlier_batch_needs() -> TestResult {
    let fixture = Fixture::new().await?;
    let draft = json!({"key": "ABC-0099", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0099", draft).await?;
    let mut first = first_plan();
    first["body"]["tasks"][1] = task("ABC-0002", "BAT-0002", &["ABC-0099"]);
    fixture.submit(&first).await?;
    fixture.applied("PRV-0001").await?;
    let mut child = child_plan();
    child["body"]["tasks"][0] = task("ABC-0099", "BAT-0003", &[]);
    assert_eq!(fixture.submit_refusals(&child).await?, guard("ABC-0099"));
    // The Batches of two Milestones have no order.
    let mut second = child.clone();
    second["key"] = json!("PRV-0009");
    second["parent_key"] = Value::Null;
    second["body"]["milestone"]["key"] = json!("MLS-0002");
    second["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
    fixture.submit(&second).await?;
    // Without the Task that needs it, the DRAFT may go to a later Batch.
    fixture.submit(&dropping(child, "ABC-0002")).await?;
    fixture.applied("PRV-0002").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_promoted_draft_with_a_run_that_has_not_ended() -> TestResult {
    let fixture = Fixture::new().await?;
    let draft = json!({"key": "ABC-0002", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0002", draft).await?;
    // The Run starts between the submit and the apply.
    fixture.submit(&first_plan()).await?;
    fixture
        .start_run("RUN-00000001", "domain.task.dispatch", "dispatch")
        .await?;
    let mut later = first_plan();
    later["key"] = json!("PRV-0002");
    for status in ["QUEUED", "RUNNING", "SUSPENDED", "RUNNING", "INTERRUPTED"] {
        if status != "QUEUED" {
            fixture.move_run("RUN-00000001", status).await?;
        }
        assert_eq!(
            fixture.apply_refusals("PRV-0001").await?,
            guard("ABC-0002"),
            "{status}"
        );
        assert_eq!(
            fixture.submit_refusals(&later).await?,
            guard("ABC-0002"),
            "{status}"
        );
    }
    let answer = fixture.submission(&later, true).await?;
    let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("RUN-00000001 is INTERRUPTED"), "{message}");
    fixture.move_run("RUN-00000001", "CANCELLED").await?;
    fixture.applied("PRV-0001").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_promoted_draft_with_a_reviewer_run_that_has_not_ended() -> TestResult {
    let fixture = Fixture::new().await?;
    let draft = json!({"key": "ABC-0002", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0002", draft).await?;
    let (worker, reviewer) = ("RUN-00000001", "RUN-00000002");
    fixture
        .start_run(worker, "domain.task.dispatch", "dispatch")
        .await?;
    fixture
        .start_run(
            reviewer,
            "runtime.run.review",
            &format!("review:{reviewer}"),
        )
        .await?;
    fixture.move_run(worker, "RUNNING").await?;
    fixture.move_run(worker, "COMPLETED").await?;
    for status in ["QUEUED", "RUNNING"] {
        if status != "QUEUED" {
            fixture.move_run(reviewer, status).await?;
        }
        assert_eq!(
            fixture.submit_refusals(&first_plan()).await?,
            guard("ABC-0002"),
            "{status}"
        );
        let answer = fixture.submission(&first_plan(), true).await?;
        let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
        assert!(message.contains(reviewer), "{message}");
    }
    fixture.move_run(reviewer, "COMPLETED").await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_dependency_on_a_cancelled_task_and_not_of_its_own() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    // ABC-0002, which depends on ABC-0001, is cancelled first.
    fixture.submit(&dropping(child_plan(), "ABC-0002")).await?;
    fixture.applied("PRV-0002").await?;
    let next = |needs: &[&str]| {
        plan(
            "PRV-0003",
            Some("PRV-0002"),
            &["BAT-0004"],
            vec![task("ABC-0004", "BAT-0004", needs)],
        )
    };
    assert_eq!(
        fixture.submit_refusals(&next(&["ABC-0002"])).await?,
        guard("ABC-0004")
    );
    // A cancelled Task needs nothing, so ABC-0001 can go too.
    fixture.submit(&dropping(next(&[]), "ABC-0001")).await?;
    fixture.applied("PRV-0003").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_cycle_through_a_filed_task() -> TestResult {
    let fixture = Fixture::new().await?;
    let draft = json!({"key": "ABC-0099", "title": "t", "intent": "i"});
    fixture.create("task", "ABC-0099", draft).await?;
    let mut first = first_plan();
    first["body"]["tasks"][0] = task("ABC-0001", "BAT-0001", &["ABC-0099"]);
    fixture.submit(&first).await?;
    fixture.applied("PRV-0001").await?;
    let mut child = child_plan();
    child["body"]["tasks"][0] = task("ABC-0099", "BAT-0003", &["ABC-0001"]);
    // The earlier Batch would wait for the later one as well.
    assert_eq!(
        fixture.submit_refusals(&child).await?,
        [guard("ABC-0099"), guard("ABC-0099")].concat()
    );
    let answer = fixture.submission(&child, true).await?;
    let message = answer["errors"][1]["message"].as_str().unwrap_or_default();
    assert!(message.contains("form a cycle"), "{message}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_task_in_a_batch_the_plan_does_not_add() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let mut child = child_plan();
    child["body"]["batches"] = json!([]);
    child["body"]["tasks"][0]["batch_ref"] = json!(urn("batch", "BAT-0001"));
    assert_eq!(fixture.submit_refusals(&child).await?, guard("ABC-0003"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_record_the_index_would_not_read() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut large = first_plan();
    large["body"]["tasks"][0]["intent"] = json!("x".repeat(STATE_BODY_CAP));
    // Both the record of the submit and the one of the apply are too large.
    assert_eq!(
        fixture.submit_refusals(&large).await?,
        [guard("PRV-0001"), guard("PRV-0001")].concat()
    );
    // Text that only the submit's record holds counts too.
    let mut large = first_plan();
    large["body"]["milestone"]["outcome"] = json!("x".repeat(STATE_BODY_CAP));
    assert_eq!(fixture.submit_refusals(&large).await?, guard("PRV-0001"));
    let answer = fixture.submission(&large, true).await?;
    let hint = answer["errors"][0]["remediation"]
        .as_str()
        .unwrap_or_default();
    assert!(
        hint.contains("first plan") && hint.contains("child revision"),
        "{hint}"
    );

    // The largest record of a submit that is still read back.
    let padded = |bytes: usize| {
        let mut plan = first_plan();
        plan["body"]["milestone"]["outcome"] = json!("x".repeat(bytes));
        plan
    };
    let submitted = Body::PlanSubmitted(PlanSubmitted {
        request: RequestStamp::new(
            "planning.plan_revision.submit",
            &format!("submit-{}", first_plan()["key"]),
            &Value::Null,
        )?,
        status: PlanRevisionStatus::Validated,
        proposal: Box::new(serde_json::from_value(padded(0))?),
    });
    let room = STATE_BODY_CAP - serde_json::to_vec(&submitted)?.len();
    assert_eq!(
        fixture.submit_refusals(&padded(room + 1)).await?,
        guard("PRV-0001")
    );
    fixture.submit(&padded(room)).await?;
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated)
    );
    fixture.applied("PRV-0001").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_an_apply_record_one_byte_too_large() -> TestResult {
    let fixture = Fixture::new().await?;
    // A child carries the Milestone's row, so its apply record can be over
    // the cap while the record of its submit is not.
    let mut first = first_plan();
    first["body"]["milestone"]["description"] = json!("x".repeat(STATE_BODY_CAP / 2));
    fixture.submit(&first).await?;
    fixture.applied("PRV-0001").await?;
    let padded = |key: &str, bytes: usize| {
        let mut plan = child_plan();
        plan["key"] = json!(key);
        plan["body"]["tasks"][0]["intent"] = json!("x".repeat(bytes));
        plan
    };
    fixture.submit(&padded("PRV-0002", 0)).await?;
    let room = match fixture.apply("PRV-0002").await {
        Ok(Applying::Write(applied)) => {
            STATE_BODY_CAP - serde_json::to_vec(&Body::PlanApplied(applied))?.len()
        }
        other => return Err(format!("{other:?}").into()),
    };
    assert_eq!(
        fixture
            .submit_refusals(&padded("PRV-0003", room + 1))
            .await?,
        guard("PRV-0003")
    );
    fixture.submit(&padded("PRV-0003", room)).await?;
    fixture.applied("PRV-0003").await?;
    assert_eq!(
        fixture.plan_status("PRV-0003").await?,
        Some(PlanRevisionStatus::Applied),
        "the index reads the record"
    );
    Ok(())
}

// Windows and its git keep to shorter paths than this branch needs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_an_apply_record_its_branch_makes_too_large() -> TestResult {
    let fixture = Fixture::new().await?;
    // Only a long branch name outweighs what the submit's record holds more
    // than the apply's.
    let branch = vec!["b".repeat(200); 4].join("/");
    git(fixture.main(), &["checkout", "--quiet", "-b", &branch])?;
    let padded = |key: &str, bytes: usize| {
        let mut small = task("ABC-0001", "BAT-0001", &[]);
        small["criteria"] = json!([]);
        small["intent"] = json!("x".repeat(bytes));
        plan(key, None, &["BAT-0001"], vec![small])
    };
    fixture.submit(&padded("PRV-0001", 0)).await?;
    let room = match fixture.apply("PRV-0001").await {
        Ok(Applying::Write(applied)) => {
            STATE_BODY_CAP - serde_json::to_vec(&Body::PlanApplied(applied))?.len()
        }
        other => return Err(format!("{other:?}").into()),
    };
    // The submit cannot count the branch, which may change until the apply.
    fixture.submit(&padded("PRV-0002", room + 1)).await?;
    assert_eq!(fixture.apply_refusals("PRV-0002").await?, guard("PRV-0002"));
    fixture.submit(&padded("PRV-0003", room)).await?;
    fixture.applied("PRV-0003").await?;
    assert_eq!(
        fixture.plan_status("PRV-0003").await?,
        Some(PlanRevisionStatus::Applied)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_child_of_an_imported_applied_plan() -> TestResult {
    let fixture = Fixture::new().await?;
    let imported = |collection: &str, key: &str, row: Value| {
        Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row,
        })
    };
    let milestone = json!({"status": "ACTIVE", "converted": {"track": "TRK-CORE"}});
    let parent = json!({"converted": {"status": "APPLIED", "milestone": "MLS-0001"}});
    fixture
        .commit(imported("milestone", "MLS-0001", milestone))
        .await?;
    fixture
        .commit(imported("plan_revision", "PRV-0001", parent))
        .await?;
    assert_eq!(
        fixture.submit_refusals(&child_plan()).await?,
        guard("PRV-0001")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_checkout_without_a_feature_branch() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    let main = fixture.main().clone();

    git(&main, &["checkout", "--quiet", "--detach"])?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("PRV-0001"));
    git(&main, &["checkout", "--quiet", "--orphan", "feature/empty"])?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("PRV-0001"));
    // The integration branch: main while no file names another.
    git(&main, &["checkout", "--quiet", "--force", "main"])?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("PRV-0001"));
    git(&main, &["checkout", "--quiet", "feature/parser"])?;
    fs::write(
        fixture.repo.config(),
        config("\n[vcs]\nintegration_branch = \"feature/parser\"\n"),
    )?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("PRV-0001"));
    // The setting may spell the branch as a reference or as a remote's.
    git(&main, &["checkout", "--quiet", "-b", "dev"])?;
    git(&main, &["remote", "add", "fork/one", "placeholder"])?;
    for spelled in [
        "dev",
        "refs/heads/dev",
        "origin/dev",
        "refs/remotes/origin/dev",
        "fork/one/dev",
        "refs/remotes/fork/one/dev",
    ] {
        fs::write(
            fixture.repo.config(),
            config(&format!("\n[vcs]\nintegration_branch = \"{spelled}\"\n")),
        )?;
        assert_eq!(
            fixture.apply_refusals("PRV-0001").await?,
            guard("PRV-0001"),
            "{spelled}"
        );
    }
    let hint = match fixture.apply("PRV-0001").await {
        Err(Stop::Refused(errors)) => errors[0].remediation.clone(),
        other => return Err(format!("{other:?}").into()),
    };
    assert!(hint.contains("feature branch"), "{hint}");

    // A folder of branches that is no remote names another branch.
    fs::write(
        fixture.repo.config(),
        config("\n[vcs]\nintegration_branch = \"team/dev\"\n"),
    )?;
    assert!(matches!(
        fixture.apply("PRV-0001").await,
        Ok(Applying::Write(_))
    ));

    // The same plan passes once the checkout does.
    fs::write(fixture.repo.config(), config(""))?;
    fixture.applied("PRV-0001").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_milestone_that_is_not_planned() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut second = child_plan();
    second["parent_key"] = Value::Null;
    fixture.submit(&second).await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    // The Milestone is ACTIVE now, so only a child of its plan changes it.
    assert_eq!(
        fixture.plan_status("PRV-0002").await?,
        Some(PlanRevisionStatus::Superseded),
        "no other first plan of the Milestone stays open"
    );
    let Err(Stop::Refused(errors)) = fixture.apply("PRV-0002").await else {
        return Err("a superseded plan was applied".into());
    };
    assert_eq!(errors[0].code, ErrorCode::IllegalTransition);
    second["key"] = json!("PRV-0004");
    assert_eq!(fixture.submit_refusals(&second).await?, guard("MLS-0001"));
    // A child of the applied plan names the Milestone of that plan.
    let mut elsewhere = child_plan();
    elsewhere["key"] = json!("PRV-0003");
    elsewhere["body"]["milestone"]["key"] = json!("MLS-0002");
    elsewhere["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
    assert_eq!(
        fixture.submit_refusals(&elsewhere).await?,
        guard("MLS-0002")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_first_plan_once_its_milestone_is_not_planned() -> TestResult {
    let fixture = Fixture::new().await?;
    let planned = json!({"key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "d"});
    fixture.create("milestone", "MLS-0001", planned).await?;
    fixture.submit(&first_plan()).await?;
    // No operation moves the Milestone and leaves the plan open, so the
    // test writes the record of the move itself.
    let moved = json!({
        "request": RequestStamp::new("domain.transition.apply", "cancel", &Value::Null)?,
        "entity": {
            "kind": "milestone",
            "move": {"key": "MLS-0001", "from": "PLANNED", "to": "CANCELLED"},
        },
    });
    fixture
        .commit(Body::EntityStatus(serde_json::from_value(moved)?))
        .await?;
    assert_eq!(fixture.apply_refusals("PRV-0001").await?, guard("MLS-0001"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_child_that_reaches_into_another_milestone() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let on_second = |mut plan: Value| {
        plan["body"]["milestone"]["key"] = json!("MLS-0002");
        plan["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
        plan
    };
    let second = plan(
        "PRV-0005",
        None,
        &["BAT-0005"],
        vec![task("ABC-0005", "BAT-0005", &[])],
    );
    fixture.submit(&on_second(second)).await?;
    fixture.applied("PRV-0005").await?;
    // MLS-0002 is ACTIVE, by another plan than the parent.
    assert_eq!(
        fixture.submit_refusals(&on_second(child_plan())).await?,
        guard("MLS-0002")
    );
    assert_eq!(
        fixture
            .submit_refusals(&dropping(child_plan(), "ABC-0005"))
            .await?,
        guard("ABC-0005")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_child_once_its_milestone_is_not_active() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    fixture.submit(&child_plan()).await?;
    let moved = json!({
        "request": RequestStamp::new("domain.transition.apply", "cancel", &Value::Null)?,
        "entity": {
            "kind": "milestone",
            "move": {"key": "MLS-0001", "from": "ACTIVE", "to": "CANCELLED"},
        },
    });
    fixture
        .commit(Body::EntityStatus(serde_json::from_value(moved)?))
        .await?;
    assert_eq!(fixture.apply_refusals("PRV-0002").await?, guard("MLS-0001"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_planned_milestone_with_an_applied_plan() -> TestResult {
    let fixture = Fixture::new().await?;
    for (collection, key, row) in [
        ("milestone", "MLS-0001", json!({"status": "PLANNED"})),
        (
            "plan_revision",
            "PRV-0009",
            json!({"converted": {"status": "APPLIED", "milestone": "MLS-0001"}}),
        ),
    ] {
        fixture
            .commit(Body::LegacyEntity(LegacyEntity {
                collection: collection.to_owned(),
                key: key.to_owned(),
                row,
            }))
            .await?;
    }
    assert_eq!(
        fixture.submit_refusals(&first_plan()).await?,
        guard("MLS-0001")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_child_that_restates_or_drops_started_work() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;

    let mut restated = child_plan();
    restated["body"]["batches"][0]["urn"] = json!(urn("batch", "BAT-0002"));
    restated["body"]["tasks"][0]["batch_ref"] = json!(urn("batch", "BAT-0002"));
    assert_eq!(fixture.submit_refusals(&restated).await?, guard("BAT-0002"));
    let mut restated = child_plan();
    restated["body"]["tasks"][0] = task("ABC-0002", "BAT-0003", &[]);
    assert_eq!(fixture.submit_refusals(&restated).await?, guard("ABC-0002"));

    // ABC-0002 stays and depends on ABC-0001.
    assert_eq!(
        fixture
            .submit_refusals(&dropping(child_plan(), "ABC-0001"))
            .await?,
        guard("ABC-0001")
    );
    // So does a Task the child itself adds.
    let mut needed = dropping(child_plan(), "ABC-0002");
    needed["body"]["tasks"][0] = task("ABC-0003", "BAT-0003", &["ABC-0002"]);
    assert_eq!(fixture.submit_refusals(&needed).await?, guard("ABC-0002"));
    assert_eq!(
        fixture
            .submit_refusals(&dropping(child_plan(), "ABC-0099"))
            .await?,
        guard("ABC-0099")
    );

    // The drop is good at the submit; the Task is claimed before the apply.
    fixture.submit(&dropping(child_plan(), "ABC-0002")).await?;
    fixture.move_task("ABC-0002", TaskStatus::Claimed).await?;
    assert_eq!(fixture.apply_refusals("PRV-0002").await?, guard("ABC-0002"));
    // A Task demoted to DRAFT is still one of the applied plan.
    fixture.move_task("ABC-0002", TaskStatus::Draft).await?;
    let mut demoted = child_plan();
    demoted["key"] = json!("PRV-0003");
    demoted["body"]["tasks"][0] = task("ABC-0002", "BAT-0003", &[]);
    assert_eq!(fixture.submit_refusals(&demoted).await?, guard("ABC-0002"));
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_an_unknown_and_a_superseded_plan() -> TestResult {
    let fixture = Fixture::new().await?;
    let refused = |applying: Result<Applying, Stop>| match applying {
        Err(Stop::Refused(errors)) => Ok(errors[0].code),
        other => Err(format!("{other:?}")),
    };
    assert_eq!(
        refused(fixture.apply("PRV-0001").await)?,
        ErrorCode::IdentityNotFound
    );
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    fixture.submit(&child_plan()).await?;
    fixture.applied("PRV-0002").await?;
    assert_eq!(
        refused(fixture.apply("PRV-0001").await)?,
        ErrorCode::IllegalTransition
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_are_all_reported_by_one_submit() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut plan = first_plan();
    plan["body"]["milestone"]["primary_track_ref"] = json!(urn("track", "TRK-NONE"));
    let tasks = &mut plan["body"]["tasks"];
    tasks[0]["criteria"][0]["id"] = json!("CR-1");
    tasks[0]["criteria"][0]["gate_ids"] = json!([]);
    tasks[0]["write_claims"] = json!([".git/config", "/etc/passwd"]);
    tasks[1]["kind"] = json!("epic");
    tasks[1]["depends_on"] = json!([urn("task", "ABC-0099")]);
    assert_eq!(
        fixture.submit_refusals(&plan).await?,
        [
            schema("ABC-0001/CR-1"),
            vec![(ErrorCode::TaskKindUnknown, "ABC-0002".to_owned())],
            guard("TRK-NONE"),
            schema("ABC-0001/CR-1"),
            guard("ABC-0001"),
            schema("ABC-0001"),
            guard("ABC-0002"),
        ]
        .concat()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_batch_that_is_not_an_empty_planned_one_of_the_milestone() -> TestResult
{
    let fixture = Fixture::new().await?;
    for milestone in ["MLS-0001", "MLS-0002"] {
        let spec = json!({"key": milestone, "track": "TRK-CORE", "title": "m", "description": "d"});
        fixture.create("milestone", milestone, spec).await?;
    }
    for (batch, milestone) in [("BAT-0008", "MLS-0002"), ("BAT-0009", "MLS-0001")] {
        let spec = json!({"key": batch, "milestone": milestone});
        fixture.create("batch", batch, spec).await?;
    }
    let naming = |batch: &str| {
        plan(
            "PRV-0001",
            None,
            &[batch],
            vec![task("ABC-0001", batch, &[])],
        )
    };
    ok(&fixture.submission(&naming("BAT-0009"), true).await?)?;
    assert_eq!(
        fixture.submit_refusals(&naming("BAT-0008")).await?,
        guard("BAT-0008"),
        "of another Milestone"
    );
    let twice = plan(
        "PRV-0001",
        None,
        &["BAT-0009", "BAT-0009"],
        vec![task("ABC-0001", "BAT-0009", &[])],
    );
    assert_eq!(fixture.submit_refusals(&twice).await?, guard("BAT-0009"));

    let moved = json!({
        "request": RequestStamp::new("test", "cancel", &Value::Null)?,
        "entity": {
            "kind": "batch",
            "move": {"key": "BAT-0009", "from": "PLANNED", "to": "CANCELLED"},
        },
    });
    fixture
        .commit(Body::EntityStatus(serde_json::from_value(moved)?))
        .await?;
    assert_eq!(
        fixture.submit_refusals(&naming("BAT-0009")).await?,
        guard("BAT-0009"),
        "CANCELLED"
    );

    // A PLANNED Batch of an applied plan holds a Task.
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0002"],
        vec![task("ABC-0003", "BAT-0002", &[])],
    );
    assert_eq!(
        fixture.submit_refusals(&child).await?,
        guard("BAT-0002"),
        "with a Task"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_required_batch_the_milestone_does_not_get() -> TestResult {
    let fixture = Fixture::new().await?;
    let requiring = |mut plan: Value, batches: &[&str]| {
        let batches: Vec<String> = batches.iter().map(|key| urn("batch", key)).collect();
        plan["body"]["milestone"]["required_batch_refs"] = json!(batches);
        plan
    };
    let unknown = requiring(first_plan(), &["BAT-0001", "BAT-0009"]);
    assert_eq!(fixture.submit_refusals(&unknown).await?, guard("BAT-0009"));
    let mut no_batch = first_plan();
    no_batch["body"]["milestone"]["required_batch_refs"] = json!([urn("task", "ABC-0001")]);
    assert_eq!(
        fixture.submit_refusals(&no_batch).await?,
        schema(&urn("task", "ABC-0001"))
    );
    fixture
        .submit(&requiring(first_plan(), &["BAT-0001"]))
        .await?;
    fixture.applied("PRV-0001").await?;
    fixture
        .submit(&requiring(child_plan(), &["BAT-0002", "BAT-0003"]))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_refusals_of_a_dropped_task_with_a_run_that_has_not_ended() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(&first_plan()).await?;
    fixture.applied("PRV-0001").await?;
    let drops = |key: &str| dropping(plan(key, Some("PRV-0001"), &[], Vec::new()), "ABC-0002");
    // The Run starts between the submit and the apply.
    fixture.submit(&drops("PRV-0002")).await?;
    fixture
        .start_run("RUN-00000001", "domain.run.create", "by-hand")
        .await?;
    let later = drops("PRV-0003");
    for (status, says) in [
        (TaskStatus::Planned, "RUN-00000001 is QUEUED"),
        // The status of the Task comes first, and alone.
        (TaskStatus::Claimed, "ABC-0002 is CLAIMED"),
    ] {
        fixture.move_task("ABC-0002", status).await?;
        assert_eq!(
            fixture.apply_refusals("PRV-0002").await?,
            guard("ABC-0002"),
            "{says}"
        );
        assert_eq!(
            fixture.submit_refusals(&later).await?,
            guard("ABC-0002"),
            "{says}"
        );
        let answer = fixture.submission(&later, true).await?;
        let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
        assert!(message.contains(says), "{message}");
    }
    fixture.move_task("ABC-0002", TaskStatus::Planned).await?;
    fixture.move_run("RUN-00000001", "CANCELLED").await?;
    fixture.applied("PRV-0002").await
}
