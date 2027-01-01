//! A submit opens one plan question that shows the plan, and the
//! operator's answer to it applies the plan, sends it back with a note or
//! cancels it.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::index::{CurrentStatus, EntityKind};
use eawf_hub::ops::Call;
use eawf_hub::ops::plan_apply::{Applying, record};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::ErrorCode;
use eawf_model::keys::Digest;
use eawf_model::plan::PlanRevisionProposal;
use eawf_model::question::{PlanChange, plan_question};
use eawf_model::rows::{BatchRow, MilestoneRow, TaskRow};
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, MilestoneStatus, PlanRevisionStatus, TaskStatus,
};
use eawf_store::log::{NewRecord, STATE_BODY_CAP};
use eawf_store::record::{Body, EntityRow, PlanSubmitted, RequestStamp, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the main checkout has checked out.
const BRANCH: &str = "feature/parser";

const SUBMIT: &str = "planning.plan_revision.submit";
const APPLY: &str = "planning.plan_revision.apply";
const ANSWER: &str = "question.answer";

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
/// the hub serving it for the operator `OP-0007`.
struct Fixture {
    _root: TempDir,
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
        fs::write(
            base.join("config.toml"),
            "schema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0007\"\n",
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
        let fixture = Self {
            _root: root,
            main,
            hub,
        };
        fixture
            .ok(
                "domain.track.create",
                json!({
                    "urn": urn("track", "TRK-CORE"),
                    "expected_revision": 0,
                    "idempotency_key": "create-track",
                    "actor": "operator:OP-0007",
                    "spec": {"key": "TRK-CORE", "name": "Core"},
                }),
            )
            .await?;
        Ok(fixture)
    }

    async fn state(&self) -> Result<Arc<RepoState>, Box<dyn Error>> {
        repo_for(&self.hub, &self.main)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    /// Calls `method` from the repository and returns its result.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.main);
        let hub = Arc::clone(&self.hub);
        Ok(self.hub.dispatch.call(method, Call { hub, params }).await?)
    }

    /// [`Fixture::call`], failing on a refusal.
    async fn ok(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let result = self.call(method, params).await?;
        if result["status"] == "refused" {
            return Err(format!("{method}: {result}").into());
        }
        Ok(result)
    }

    /// The code and the texts of the refusal of `method`, which must write
    /// no record.
    async fn refused(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(String, String), Box<dyn Error>> {
        let state = self.state().await?;
        let before = state.read(|index| index.last_seq());
        let result = self.call(method, params).await?;
        assert_eq!(state.read(|index| index.last_seq()), before, "{result}");
        let error = &result["errors"][0];
        let code = error["code"].as_str().ok_or_else(|| result.to_string())?;
        let text = format!("{} {}", error["message"], error["remediation"]);
        Ok((code.to_owned(), text))
    }

    /// Reads the set or question `key`.
    async fn read(&self, key: &str) -> Result<Value, Box<dyn Error>> {
        self.ok("question.read", json!({"key": key})).await
    }

    async fn submit(&self, proposal: Value) -> Result<Value, Box<dyn Error>> {
        self.ok(SUBMIT, submission(proposal)).await
    }

    /// Files the PLANNED Milestone of the plans.
    async fn milestone(&self) -> TestResult {
        self.ok(
            "domain.milestone.create",
            json!({
                "urn": urn("milestone", "MLS-0001"),
                "expected_revision": 0,
                "idempotency_key": "create-milestone",
                "actor": "operator:OP-0007",
                "spec": {"key": "MLS-0001", "track": "TRK-CORE", "title": "old", "description": "old"},
            }),
        )
        .await?;
        Ok(())
    }

    /// The create request of the Batch `key` of MLS-0001, titled "By hand".
    fn batch(key: &str) -> Value {
        json!({
            "urn": urn("batch", key),
            "expected_revision": 0,
            "idempotency_key": format!("create-{key}"),
            "actor": "operator:OP-0007",
            "spec": {"key": key, "milestone": "MLS-0001", "title": "By hand"},
        })
    }

    /// Whether the Batch `key` is in `status`.
    async fn batch_is(&self, key: &str, status: BatchStatus) -> Result<bool, Box<dyn Error>> {
        let state = self.state().await?;
        let runs = state.load_runs().await?;
        let batch = EntityRef::Batch(key.parse()?);
        let status = CurrentStatus::Known(EntityStatus::Batch(status));
        Ok(state.read(|index| index.status(&batch, runs)) == Some(status))
    }

    /// Files the DRAFT Task `key`.
    async fn draft(&self, key: &str) -> TestResult {
        self.ok(
            "domain.task.create",
            json!({
                "urn": urn("task", key),
                "expected_revision": 0,
                "idempotency_key": format!("create-{key}"),
                "actor": "operator:OP-0007",
                "spec": {"key": key, "title": "old", "intent": "old"},
            }),
        )
        .await?;
        Ok(())
    }

    async fn plan_status(&self, key: &str) -> Result<Option<PlanRevisionStatus>, Box<dyn Error>> {
        let state = self.state().await?;
        Ok(state.read(|index| index.plan(key).map(|(_, status)| status)))
    }

    async fn milestone_status(&self) -> Result<Option<CurrentStatus>, Box<dyn Error>> {
        let state = self.state().await?;
        let runs = state.load_runs().await?;
        let milestone = EntityRef::Milestone("MLS-0001".parse()?);
        Ok(state.read(|index| index.status(&milestone, runs)))
    }

    /// The Batches, the filed Tasks and the cancelled Tasks of the record
    /// that would apply the plan `key`, each sorted.
    async fn applying(&self, key: &str) -> Result<[Vec<String>; 3], Box<dyn Error>> {
        let state = self.state().await?;
        let alone = state.mutating().await;
        let applying = record(&self.hub, &state, &alone, &key.parse()?)
            .await
            .map_err(|stop| format!("{stop:?}"))?;
        let Applying::Write(applied) = applying else {
            return Err(format!("{key} is applied already").into());
        };
        Ok([
            applied
                .batches
                .iter()
                .map(|row| row.key.to_string())
                .collect(),
            applied
                .tasks
                .iter()
                .map(|row| row.key.to_string())
                .collect(),
            applied.cancelled.iter().map(ToString::to_string).collect(),
        ]
        .map(sorted))
    }

    /// The lines of `kind` in the repository's log.
    fn lines(&self, kind: &str) -> Result<usize, Box<dyn Error>> {
        let layout = Repo {
            main_root: self.main.clone(),
            class: Class::Managed,
        };
        let kind = format!("\"kind\":\"{kind}\"");
        let mut pending = vec![layout.runtime(RuntimeKind::Log)?];
        let mut count = 0;
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let text = fs::read_to_string(&path)?;
                    count += text.lines().filter(|line| line.contains(&kind)).count();
                }
            }
        }
        Ok(count)
    }
}

fn hub(home: &Path) -> Result<Arc<Hub>, Box<dyn Error>> {
    let instance = Instance::parse("test-plan-ask")?;
    let settings = Settings::new(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: instance.clone(),
    });
    let mut parts = HubParts::new(
        PeerIdentity::Uid(0),
        Repos::new(settings),
        RegistryTask::load(Identity::running(instance, home.to_path_buf())),
    );
    parts.workers.user_config = home.join("config.toml");
    Ok(Arc::new(Hub::new(parts)))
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

/// The submit request of `proposal`.
fn submission(proposal: Value) -> Value {
    json!({
        "idempotency_key": format!("submit-{}", proposal["key"]),
        "proposal": proposal,
        "actor": "ABC-PLANNER",
    })
}

/// The answer of `question` with `options`, under the idempotency key `key`.
fn pick(key: &str, question: &str, options: &[&str]) -> Value {
    json!({
        "key": question,
        "option_ids": {question: options},
        "added_options": {},
        "note": {},
        "all_recommended": false,
        "except": [],
        "channel": "cli",
        "expected_revision": 1,
        "idempotency_key": key,
    })
}

/// `params` with the field `name` set to `value`.
fn with(mut params: Value, name: &str, value: Value) -> Value {
    params[name] = value;
    params
}

/// The Batches, the filed Tasks and the dropped Tasks that the tree of
/// `question` shows, each sorted.
fn shown(question: &Value) -> [Vec<String>; 3] {
    let (mut batches, mut tasks, mut dropped) = (Vec::new(), Vec::new(), Vec::new());
    let mut group = "";
    let nodes = question["display"][0]["nodes"].as_array();
    for node in nodes.into_iter().flatten() {
        let label = node["label"].as_str().unwrap_or_default();
        let key = label.split(' ').next().unwrap_or_default().to_owned();
        if node["depth"] == 0 {
            group = label;
            if key.starts_with("BAT-") {
                batches.push(key);
            }
        } else if group.starts_with("BAT-") {
            tasks.push(key);
        } else if group == "Dropped Tasks" {
            dropped.push(key);
        }
    }
    [batches, tasks, dropped].map(sorted)
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

/// The status `status` of a Milestone the hub knows.
fn milestone_is(status: MilestoneStatus) -> Option<CurrentStatus> {
    Some(CurrentStatus::Known(EntityStatus::Milestone(status)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_shows_the_plan_and_a_repeated_submit_opens_no_second_one() -> TestResult {
    let fixture = Fixture::new().await?;
    let first = fixture.submit(first_plan()).await?;
    assert_eq!(first["result"]["question"], "QSET-0001", "{first}");
    assert_eq!(first["warnings"], json!([]));

    let view = fixture.read("QSET-0001").await?;
    assert_eq!(view["questions"].as_array().map(Vec::len), Some(1));
    let question = &view["questions"][0];
    assert_eq!(question["kind"], "approval");
    assert_eq!(question["gate"], "plan");
    assert_eq!(question["protected"], true);
    assert_eq!(question["bulk_eligible"], false);
    assert_eq!(question["status"], "WAITING");
    assert_eq!(question["subject_ref"], urn("milestone", "MLS-0001"));
    assert_eq!(
        question["on_seal"],
        json!({"variant": "ApplyPlan", "plan": "PRV-0001"})
    );
    let digest = question["bound_digest"].as_str().unwrap_or_default();
    assert!(digest.starts_with("sha256:"), "{question}");
    let options = question["options"].as_array().ok_or("no options")?;
    let ids: Vec<&Value> = options.iter().map(|option| &option["id"]).collect();
    assert_eq!(ids, ["approve", "revise", "cancel"]);
    assert!(options.iter().all(|option| option["recommended"] == false));
    let note = |needs: &str| {
        format!("effort M; {needs}; claims src/parser/, tests/parser.rs; 1 criterion; 1 gate")
    };
    let nodes = question["display"][0]["nodes"]
        .as_array()
        .ok_or("no tree")?;
    let shown: Vec<(u64, &str, Option<&str>)> = nodes
        .iter()
        .map(|node| {
            (
                node["depth"].as_u64().unwrap_or(9),
                node["label"].as_str().unwrap_or_default(),
                node["note"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                0,
                "MLS-0001 Ship the parser",
                Some("new; becomes ACTIVE under TRK-CORE on the branch then checked out")
            ),
            (0, "BAT-0002 Deliver BAT-0002", None),
            // By priority, as the apply files them.
            (1, "ABC-0002 Do ABC-0002", Some(&*note("needs no Task"))),
            (1, "ABC-0003 Do ABC-0003", Some(&*note("needs ABC-0002"))),
            (0, "BAT-0001 Deliver BAT-0001", None),
            (1, "ABC-0001 Do ABC-0001", Some(&*note("needs ABC-0003"))),
        ]
    );

    let again = fixture.submit(first_plan()).await?;
    assert_eq!(again["result"]["replayed"], true);
    assert_eq!(again["result"]["question"], "QSET-0001");
    assert_eq!(fixture.lines("question.set")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_approved_seals_once_and_applies_the_plan_once() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let (code, text) = fixture
        .refused(
            APPLY,
            json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "apply"}),
        )
        .await?;
    assert_eq!(code, "protected_approval_required");
    assert!(text.contains("ACT-0001"), "{text}");

    let request = pick("reply-1", "ACT-0001", &["approve"]);
    let sealed = fixture.ok(ANSWER, request.clone()).await?;
    assert_eq!(sealed["resolutions"][0]["principal"], "OP-0007");
    assert_eq!(sealed["resolutions"][0]["via"], "direct");
    let again = fixture.ok(ANSWER, request).await?;
    assert_eq!(again["replayed"], true);
    assert_eq!(again["resolutions"], sealed["resolutions"]);

    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "SEALED");
    assert_eq!(fixture.lines("question.set")?, 2, "opened and sealed");
    assert_eq!(fixture.lines("plan.applied")?, 1);
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied)
    );
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Active)
    );
    let applied = fixture
        .ok(
            APPLY,
            json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "apply"}),
        )
        .await?;
    assert_eq!(applied["result"]["replayed"], true);
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_sent_back_needs_a_note_and_leaves_the_plan_to_a_child() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let revise = || pick("reply-1", "ACT-0001", &["revise"]);
    for request in [revise(), with(revise(), "note", json!({"ACT-0001": "  "}))] {
        let (code, text) = fixture.refused(ANSWER, request).await?;
        assert_eq!(code, "usage_error");
        assert!(text.contains("--note"), "{text}");
    }
    let note = json!({"ACT-0001": "split the parser Task"});
    fixture.ok(ANSWER, with(revise(), "note", note)).await?;

    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WITHDRAWN");
    assert_eq!(question["resolution"]["note"], "split the parser Task");
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated)
    );
    assert_eq!(fixture.lines("plan.applied")?, 0);
    let (code, text) = fixture
        .refused(
            APPLY,
            json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "apply"}),
        )
        .await?;
    assert_eq!(code, "protected_approval_required");
    assert!(text.contains("names PRV-0001 as its parent"), "{text}");

    let mut child = first_plan();
    child["key"] = json!("PRV-0002");
    child["parent_key"] = json!("PRV-0001");
    let submitted = fixture.submit(child).await?;
    assert_eq!(submitted["result"]["question"], "QSET-0002");
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["resolution"]["note"], "split the parser Task");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_of_a_child_names_the_applied_plan_as_the_next_parent() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    let child = |key: &str| {
        plan(
            key,
            Some("PRV-0001"),
            &["BAT-0003"],
            vec![task("ABC-0004", "BAT-0003", "P1", &["ABC-0002"])],
        )
    };
    fixture.submit(child("PRV-0002")).await?;
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied),
        "only a VALIDATED parent is superseded by the submit"
    );
    let question = &fixture.read("ACT-0002").await?["questions"][0];
    let consequence = question["options"][1]["consequence"].as_str();
    assert!(
        consequence.is_some_and(|text| text.contains("names PRV-0001 as its parent")),
        "{consequence:?}"
    );
    let revise = pick("reply-2", "ACT-0002", &["revise"]);
    fixture
        .ok(ANSWER, with(revise, "note", json!({"ACT-0002": "smaller"})))
        .await?;
    fixture.submit(child("PRV-0003")).await?;
    fixture
        .ok(ANSWER, pick("reply-3", "ACT-0003", &["approve"]))
        .await?;
    assert_eq!(
        fixture.plan_status("PRV-0003").await?,
        Some(PlanRevisionStatus::Applied)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_of_a_sibling_is_withdrawn_when_the_applied_plan_gets_a_new_child()
-> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    let child = |key: &str| {
        plan(
            key,
            Some("PRV-0001"),
            &["BAT-0003"],
            vec![task("ABC-0004", "BAT-0003", "P1", &[])],
        )
    };
    // One child is sent back, the next one is replaced unanswered.
    fixture.submit(child("PRV-0002")).await?;
    let revise = pick("reply-2", "ACT-0002", &["revise"]);
    fixture
        .ok(ANSWER, with(revise, "note", json!({"ACT-0002": "smaller"})))
        .await?;
    let (_, text) = fixture
        .refused(
            APPLY,
            json!({"key": "PRV-0002", "expected_revision": 1, "idempotency_key": "apply"}),
        )
        .await?;
    assert!(text.contains("names PRV-0001 as its parent"), "{text}");
    fixture.submit(child("PRV-0003")).await?;
    fixture.submit(child("PRV-0004")).await?;

    for (key, status) in [
        ("PRV-0001", PlanRevisionStatus::Applied),
        ("PRV-0002", PlanRevisionStatus::Superseded),
        ("PRV-0003", PlanRevisionStatus::Superseded),
        ("PRV-0004", PlanRevisionStatus::Validated),
    ] {
        assert_eq!(fixture.plan_status(key).await?, Some(status), "{key}");
    }
    let sent_back = &fixture.read("ACT-0002").await?["questions"][0];
    assert_eq!(sent_back["resolution"]["note"], "smaller");
    let replaced = &fixture.read("ACT-0003").await?["questions"][0];
    assert_eq!(replaced["status"], "WITHDRAWN");
    assert_eq!(replaced["resolution"], Value::Null);
    let waiting = fixture
        .ok("question.read", json!({"status": "waiting"}))
        .await?;
    assert_eq!(waiting["sets"].as_array().map(Vec::len), Some(1));
    let (code, _) = fixture
        .refused(ANSWER, pick("reply-3", "ACT-0003", &["approve"]))
        .await?;
    assert_eq!(code, "illegal_transition");
    fixture
        .ok(ANSWER, pick("reply-3", "ACT-0004", &["approve"]))
        .await?;
    assert_eq!(
        fixture.plan_status("PRV-0004").await?,
        Some(PlanRevisionStatus::Applied)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_shows_dropped_tasks_and_cuts_a_long_outcome() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    let mut child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P1", &[])],
    );
    child["body"]["milestone"]["outcome"] = json!("o".repeat(4001));
    child["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);
    fixture.submit(child).await?;
    let question = &fixture.read("ACT-0002").await?["questions"][0];
    let explanation = &question["explanation"];
    assert_eq!(
        explanation["summary"],
        "Once approved, MLS-0001 is ACTIVE and gets 1 Batch and 1 Task, and drops 1 Task; it has 1 Batch already. eawf plan show PRV-0002 prints the intents, criteria and gate commands."
    );
    let body = explanation["body"].as_str().ok_or("no body")?;
    let cut = "\n[cut here: eawf plan show PRV-0002 prints the whole outcome]";
    assert_eq!(body.len(), 4000);
    assert_eq!(body.strip_suffix(cut), Some(&*"o".repeat(4000 - cut.len())));
    let nodes = question["display"][0]["nodes"]
        .as_array()
        .ok_or("no tree")?;
    assert_eq!(
        nodes[0]["note"],
        "its own fields stay as they are; PRV-0001 is SUPERSEDED"
    );
    let shown: Vec<(&str, Option<&str>)> = nodes[3..]
        .iter()
        .map(|node| {
            (
                node["label"].as_str().unwrap_or_default(),
                node["note"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("Dropped Tasks", None),
            ("ABC-0001", Some("not needed")),
            ("Batches cancelled with them", None),
            ("BAT-0001", None),
            ("Batches it has already", None),
            ("BAT-0002 Deliver BAT-0002", None),
        ]
    );
    fixture
        .ok(ANSWER, pick("reply-2", "ACT-0002", &["approve"]))
        .await?;
    let state = fixture.state().await?;
    let runs = state.load_runs().await?;
    let batch = EntityRef::Batch("BAT-0001".parse()?);
    assert_eq!(
        state.read(|index| index.status(&batch, runs)),
        Some(CurrentStatus::Known(EntityStatus::Batch(
            BatchStatus::Cancelled
        )))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_names_an_adopted_milestone_a_promoted_draft_and_an_exclusive_task()
-> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    fixture.draft("ABC-0002").await?;
    let mut proposal = first_plan();
    proposal["body"]["tasks"][1]["exclusive"] = json!(true);
    fixture.submit(proposal).await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    let nodes = &question["display"][0]["nodes"];
    let note = |at: usize| nodes[at]["note"].as_str().unwrap_or_default();
    assert!(note(0).starts_with("is there already"), "{nodes}");
    assert_eq!(nodes[2]["label"], "ABC-0002 Do ABC-0002");
    assert!(
        note(2).ends_with("; runs alone in its Milestone; replaces the DRAFT of this key"),
        "{nodes}"
    );
    assert!(note(3).ends_with("; 1 gate"), "{nodes}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_does_not_open_for_a_task_whose_batch_is_of_another_repository() -> TestResult
{
    let fixture = Fixture::new().await?;
    let mut proposal = first_plan();
    let other = urn("batch", "BAT-0001").replace("ABC/batch", "ABC/ABC/XYZ/batch");
    proposal["body"]["tasks"][2]["batch_ref"] = json!(other);
    let (code, text) = fixture.refused(SUBMIT, submission(proposal)).await?;
    assert_eq!(code, "schema_validation_failed", "{text}");
    assert!(text.contains(&other), "{text}");
    assert_eq!(fixture.lines("question.set")?, 0);
    Ok(())
}

#[test]
fn plan_question_refuses_a_task_in_no_batch() -> TestResult {
    let proposal: PlanRevisionProposal = serde_json::from_value(first_plan())?;
    let row = |batch: Option<&str>| -> Result<TaskRow, serde_json::Error> {
        let mut row = json!({
            "key": "ABC-0001",
            "title": "Do ABC-0001",
            "kind": "feature",
            "intent": "The intent",
            "criteria": [],
            "write_claims": [],
            "status": "PLANNED",
        });
        if let Some(batch) = batch {
            row["batch"] = json!(batch);
        }
        serde_json::from_value(row)
    };
    let milestone: MilestoneRow = serde_json::from_value(json!({
        "key": "MLS-0001",
        "track": "TRK-CORE",
        "title": "Ship the parser",
        "description": "",
        "status": "ACTIVE",
    }))?;
    let batches = [BatchRow {
        key: "BAT-0001".parse()?,
        milestone: "MLS-0001".parse()?,
        status: BatchStatus::Planned,
        title: None,
    }];
    let digest = format!("sha256:{}", "0".repeat(64));
    let asked = |tasks: &[TaskRow]| -> Result<_, Box<dyn Error>> {
        let change = PlanChange {
            supersedes: None,
            milestone: &milestone,
            adopted: false,
            batches: &batches,
            tasks,
            promoted: &[],
            cancelled: &[],
            emptied: &[],
            adopted_batches: &[],
            kept: &[],
            rivals: false,
        };
        let digest = Digest::try_from(digest.clone())?;
        Ok(plan_question(&proposal, digest, &proposal.key, &change))
    };
    assert!(asked(&[])?.is_ok());
    assert!(asked(&[row(Some("BAT-0001"))?])?.is_ok());
    for batch in [None, Some("BAT-0009")] {
        let refused = asked(&[row(batch)?])?.err().ok_or("a hidden Task")?;
        assert_eq!(refused.code, ErrorCode::SchemaValidationFailed);
        assert!(refused.message.contains("ABC-0001"), "{}", refused.message);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_shows_the_batches_and_tasks_its_approval_applies() -> TestResult {
    // Another spelling of the Batch, which the apply reads as BAT-0001.
    let other = urn("batch", "BAT-0001").replace("ABC/batch", "ABC/ABC/ABC/batch");
    let mut respelled = first_plan();
    respelled["body"]["tasks"][2]["batch_ref"] = json!(other);
    // Drops that cancel nothing, as the parent was never applied.
    let mut repair = first_plan();
    repair["key"] = json!("PRV-0002");
    repair["parent_key"] = json!("PRV-0001");
    let tasks = repair["body"]["tasks"].as_array_mut().ok_or("tasks")?;
    tasks.truncate(2);
    let batches = repair["body"]["batches"].as_array_mut().ok_or("batches")?;
    batches.truncate(1);
    repair["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);
    let mut child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![
            task("ABC-0004", "BAT-0003", "P1", &[]),
            task("ABC-0005", "BAT-0003", "P0", &[]),
        ],
    );
    child["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);

    for (name, first, second, approve_first) in [
        ("plain", first_plan(), None, false),
        ("respelled", respelled, None, false),
        ("repair", first_plan(), Some(repair), false),
        ("child", first_plan(), Some(child), true),
    ] {
        let fixture = Fixture::new().await?;
        // Each plan that names ABC-0002 or ABC-0005 promotes the DRAFT.
        for key in ["ABC-0002", "ABC-0005"] {
            fixture.draft(key).await?;
        }
        fixture.submit(first).await?;
        let mut last = ("ACT-0001", "PRV-0001");
        if let Some(second) = second {
            if approve_first {
                let approve = pick("reply-1", "ACT-0001", &["approve"]);
                fixture.ok(ANSWER, approve).await?;
            }
            fixture.submit(second).await?;
            last = ("ACT-0002", "PRV-0002");
        }
        let (asked, key) = last;
        let question = &fixture.read(asked).await?["questions"];
        let question = question
            .as_array()
            .and_then(|all| all.last())
            .ok_or("no question")?;
        assert_eq!(shown(question), fixture.applying(key).await?, "{name}");
        fixture
            .ok(ANSWER, pick("reply-2", asked, &["approve"]))
            .await?;
        assert_eq!(
            fixture.plan_status(key).await?,
            Some(PlanRevisionStatus::Applied),
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_cancelled_supersedes_the_plan_and_its_planned_milestone() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["cancel"]))
        .await?;

    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "SEALED");
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Cancelled)
    );
    assert_eq!(fixture.lines("plan.applied")?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_cancelled_for_a_child_leaves_the_active_milestone() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    let child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P1", &[])],
    );
    fixture.submit(child).await?;
    fixture
        .ok(ANSWER, pick("reply-2", "ACT-0002", &["cancel"]))
        .await?;
    assert_eq!(
        fixture.plan_status("PRV-0002").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied)
    );
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Active)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_of_a_replaced_plan_is_withdrawn_and_takes_no_answer() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let mut child = first_plan();
    child["key"] = json!("PRV-0002");
    child["parent_key"] = json!("PRV-0001");
    fixture.submit(child).await?;

    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WITHDRAWN");
    assert_eq!(question["resolution"], Value::Null);
    let (code, text) = fixture
        .refused(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    assert_eq!(code, "illegal_transition");
    assert!(text.contains("withdrawn"), "{text}");

    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0002", &["approve"]))
        .await?;
    assert_eq!(
        fixture.plan_status("PRV-0002").await?,
        Some(PlanRevisionStatus::Applied)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_refuses_an_approval_whose_effect_is_no_longer_the_one_shown() -> TestResult {
    for (name, now) in [
        ("draft", "replaces the DRAFT of this key"),
        ("milestone", "is there already"),
    ] {
        let fixture = Fixture::new().await?;
        fixture.submit(first_plan()).await?;
        if name == "draft" {
            fixture.draft("ABC-0002").await?;
        } else {
            fixture.milestone().await?;
        }
        let approve = pick("reply-1", "ACT-0001", &["approve"]);
        let (code, text) = fixture.refused(ANSWER, approve).await?;
        assert_eq!(code, "transition_guard_failed", "{name}: {text}");
        assert!(
            text.contains(now) && text.contains("names PRV-0001 as its parent"),
            "{name}: {text}"
        );
        let question = &fixture.read("ACT-0001").await?["questions"][0];
        assert_eq!(question["status"], "WAITING", "{name}");

        let mut child = first_plan();
        child["key"] = json!("PRV-0002");
        child["parent_key"] = json!("PRV-0001");
        fixture.submit(child).await?;
        fixture
            .ok(ANSWER, pick("reply-1", "ACT-0002", &["approve"]))
            .await?;
        assert_eq!(
            fixture.plan_status("PRV-0002").await?,
            Some(PlanRevisionStatus::Applied),
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_refusal_names_the_change_and_not_a_renamed_milestone() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    let child = plan(
        "PRV-0002",
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P1", &[])],
    );
    fixture.submit(child).await?;
    fixture
        .ok(
            "domain.edit",
            json!({
                "entity": "MLS-0001",
                "set": {"title": "Renamed"},
                "expected_revision": 1,
                "idempotency_key": "rename",
            }),
        )
        .await?;
    // Another difference is still refused, and is the one named.
    fixture.draft("ABC-0004").await?;
    let approve = pick("reply-2", "ACT-0002", &["approve"]);
    let (code, text) = fixture.refused(ANSWER, approve).await?;
    assert_eq!(code, "transition_guard_failed");
    assert!(
        text.contains("replaces the DRAFT") && !text.contains("Renamed"),
        "{text}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_says_when_its_approval_supersedes_other_plans() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut rival = first_plan();
    rival["key"] = json!("PRV-0002");
    let supersedes = |question: &Value| {
        let text = question["options"][0]["consequence"].as_str();
        text.is_some_and(|text| text.ends_with("; every other open plan of MLS-0001 is SUPERSEDED"))
    };
    fixture.submit(first_plan()).await?;
    fixture.submit(rival).await?;
    let first = &fixture.read("ACT-0001").await?["questions"][0];
    assert!(!supersedes(first), "{first}");
    let second = &fixture.read("ACT-0002").await?["questions"][0];
    assert!(supersedes(second), "{second}");

    // The rival came after the first question and does not block its answer.
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    for (plan, status) in [
        ("PRV-0001", PlanRevisionStatus::Applied),
        ("PRV-0002", PlanRevisionStatus::Superseded),
    ] {
        assert_eq!(fixture.plan_status(plan).await?, Some(status), "{plan}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_says_when_its_cancel_supersedes_other_plans() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    let mut rival = first_plan();
    rival["key"] = json!("PRV-0002");
    let supersedes = |question: &Value| {
        let text = question["options"][2]["consequence"].as_str();
        text.is_some_and(|text| {
            text.ends_with(
                "CANCELLED if it is PLANNED, which supersedes every other open plan of it",
            )
        })
    };
    fixture.submit(first_plan()).await?;
    fixture.submit(rival).await?;
    let first = &fixture.read("ACT-0001").await?["questions"][0];
    assert!(!supersedes(first), "{first}");
    let second = &fixture.read("ACT-0002").await?["questions"][0];
    assert!(supersedes(second), "{second}");

    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0002", &["cancel"]))
        .await?;
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Cancelled)
    );
    for plan in ["PRV-0001", "PRV-0002"] {
        assert_eq!(
            fixture.plan_status(plan).await?,
            Some(PlanRevisionStatus::Superseded),
            "{plan}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_stays_open_when_a_plan_of_another_milestone_names_its_plan() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let mut other = first_plan();
    other["key"] = json!("PRV-0002");
    other["parent_key"] = json!("PRV-0001");
    other["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0002"));
    other["body"]["milestone"]["key"] = json!("MLS-0002");
    let (code, text) = fixture.refused(SUBMIT, submission(other)).await?;
    assert_eq!(code, "transition_guard_failed", "{text}");
    for key in ["PRV-0001", "MLS-0001", "PRV-0002", "MLS-0002"] {
        assert!(text.contains(key), "{key}: {text}");
    }
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated)
    );
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_is_withdrawn_when_another_cancel_takes_its_milestone() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    fixture.submit(first_plan()).await?;
    let mut rival = first_plan();
    rival["key"] = json!("PRV-0002");
    fixture.submit(rival).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["cancel"]))
        .await?;
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Cancelled)
    );
    assert_eq!(
        fixture.plan_status("PRV-0002").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    let question = &fixture.read("ACT-0002").await?["questions"][0];
    assert_eq!(question["status"], "WITHDRAWN");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_too_large_for_its_record_refuses_the_submit() -> TestResult {
    let fixture = Fixture::new().await?;
    let padded = |bytes: usize| {
        let mut plan = first_plan();
        plan["body"]["batches"][0]["title"] = json!("b".repeat(bytes));
        plan
    };
    let submitted = Body::PlanSubmitted(PlanSubmitted {
        request: RequestStamp::new(
            SUBMIT,
            &format!("submit-{}", first_plan()["key"]),
            &Value::Null,
        )?,
        status: PlanRevisionStatus::Validated,
        proposal: Box::new(serde_json::from_value(padded(0))?),
    });
    // The submit's own record still fits; its question does not.
    let room = STATE_BODY_CAP - serde_json::to_vec(&submitted)?.len();
    let (code, text) = fixture.refused(SUBMIT, submission(padded(room))).await?;
    assert_eq!(code, "schema_validation_failed", "{text}");
    assert!(text.contains("the question set"), "{text}");
    assert_eq!(fixture.plan_status("PRV-0001").await?, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_is_withdrawn_when_a_rival_plan_is_applied() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let mut rival = first_plan();
    rival["key"] = json!("PRV-0002");
    fixture.submit(rival).await?;
    for key in ["ACT-0001", "ACT-0002"] {
        let question = &fixture.read(key).await?["questions"][0];
        assert_eq!(question["status"], "WAITING", "{key}");
    }
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0002", &["approve"]))
        .await?;
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Superseded)
    );
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WITHDRAWN");
    assert_eq!(question["resolution"], Value::Null);
    Ok(())
}

/// The label and the note of each node of the tree of `question`.
fn nodes(question: &Value) -> Vec<(&str, Option<&str>)> {
    let nodes = question["display"][0]["nodes"].as_array();
    nodes
        .into_iter()
        .flatten()
        .map(|node| {
            let label = node["label"].as_str().unwrap_or_default();
            (label, node["note"].as_str())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_lists_the_batches_the_milestone_has_already() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    fixture
        .ok("domain.batch.create", Fixture::batch("BAT-0003"))
        .await?;
    fixture.submit(first_plan()).await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    let nodes = nodes(question);
    assert_eq!(
        nodes[nodes.len() - 2..],
        [("Batches it has already", None), ("BAT-0003 By hand", None)]
    );
    for text in [
        &question["explanation"]["summary"],
        &question["options"][0]["consequence"],
    ] {
        let text = text.as_str().unwrap_or_default();
        assert!(
            text.contains("gets 2 Batches and 3 Tasks; it has 1 Batch already"),
            "{text}"
        );
    }

    // One more made by hand is not in the tree the operator saw.
    fixture
        .ok("domain.batch.create", Fixture::batch("BAT-0004"))
        .await?;
    let approve = || pick("reply-1", "ACT-0001", &["approve"]);
    let (code, text) = fixture.refused(ANSWER, approve()).await?;
    assert_eq!(code, "transition_guard_failed");
    assert!(text.contains("BAT-0004"), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_cancelled_cancels_the_planned_batches_and_takes_no_new_one() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    fixture
        .ok("domain.batch.create", Fixture::batch("BAT-0003"))
        .await?;
    fixture.submit(first_plan()).await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    let text = question["options"][2]["consequence"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.ends_with("MLS-0001, with its PLANNED Batches, is CANCELLED if it is PLANNED"),
        "{text}"
    );
    // No verb files a Task in such a Batch; a log may hold one all the same.
    let state = fixture.state().await?;
    for (key, status) in [("ABC-0007", "PLANNED"), ("ABC-0008", "DROPPED")] {
        let created = json!({
            "request": RequestStamp::new("test", key, &Value::Null)?,
            "entity": {"kind": "task", "row": {
                "key": key,
                "title": key,
                "kind": "feature",
                "intent": "",
                "criteria": [],
                "write_claims": [],
                "effort_bucket": null,
                "batch": "BAT-0003",
                "status": status,
            }},
        });
        let body = Body::EntityCreated(serde_json::from_value(created)?);
        let actor = "hub".to_owned();
        state.submit(NewRecord { actor, body })?.await?;
    }
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["cancel"]))
        .await?;
    assert_eq!(
        fixture.milestone_status().await?,
        milestone_is(MilestoneStatus::Cancelled)
    );
    assert!(fixture.batch_is("BAT-0003", BatchStatus::Cancelled).await?);
    let runs = state.load_runs().await?;
    for (key, status) in [
        ("ABC-0007", TaskStatus::Cancelled),
        ("ABC-0008", TaskStatus::Dropped),
    ] {
        let task = EntityRef::Task(key.parse()?);
        assert_eq!(
            state.read(|index| index.status(&task, runs)),
            Some(CurrentStatus::Known(EntityStatus::Task(status))),
            "{key}"
        );
    }

    let (code, text) = fixture
        .refused("domain.batch.create", Fixture::batch("BAT-0004"))
        .await?;
    assert_eq!(code, "transition_guard_failed");
    assert!(text.contains("MLS-0001 is CANCELLED"), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_approved_adopts_an_empty_batch_with_the_title_and_place_of_the_plan()
-> TestResult {
    let fixture = Fixture::new().await?;
    fixture.milestone().await?;
    for key in ["BAT-0001", "BAT-0003"] {
        fixture
            .ok("domain.batch.create", Fixture::batch(key))
            .await?;
    }
    fixture.submit(first_plan()).await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    let nodes = nodes(question);
    let replaces = Some("replaces the Batch of this key");
    assert!(
        nodes.contains(&("BAT-0001 Deliver BAT-0001", replaces)),
        "{nodes:?}"
    );
    assert!(nodes.contains(&("BAT-0002 Deliver BAT-0002", None)));
    assert_eq!(nodes[nodes.len() - 1], ("BAT-0003 By hand", None));
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;

    let state = fixture.state().await?;
    let (batches, title) = state.read(|index| {
        let batches = index.milestone_batches("MLS-0001").iter();
        let title = match index.row(EntityKind::Batch, "BAT-0001") {
            Some(EntityRow::Batch(row)) => row.title.clone(),
            _ => None,
        };
        (batches.map(ToString::to_string).collect::<Vec<_>>(), title)
    });
    assert_eq!(batches, ["BAT-0003", "BAT-0002", "BAT-0001"]);
    assert_eq!(title.as_deref(), Some("Deliver BAT-0001"));
    assert!(fixture.batch_is("BAT-0001", BatchStatus::Planned).await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_question_is_the_only_way_to_drop_a_task_with_a_batch() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    fixture.draft("ABC-0009").await?;
    let to = |key: &str, status: &str, revision: u64| {
        json!({
            "entity": {"kind": "task", "key": key},
            "to": status,
            "expected_revision": revision,
            "idempotency_key": format!("{key}-{status}-{revision}"),
        })
    };
    let moves = "domain.transition.apply";
    fixture.ok(moves, to("ABC-0001", "DRAFT", 1)).await?;
    let (code, text) = fixture.refused(moves, to("ABC-0001", "DROPPED", 2)).await?;
    assert_eq!(code, "transition_guard_failed");
    for named in [
        "BAT-0001",
        "eawf plan submit",
        "eawf task edit ABC-0001 --to PLANNED",
    ] {
        assert!(text.contains(named), "{named}: {text}");
    }
    // A backlog row in no Batch is still removed by hand.
    fixture.ok(moves, to("ABC-0009", "DROPPED", 1)).await?;

    // The way the refusal names works.
    fixture.ok(moves, to("ABC-0001", "PLANNED", 2)).await?;
    let mut child = plan("PRV-0002", Some("PRV-0001"), &[], Vec::new());
    child["body"]["dropped_tasks"] =
        json!([{"task_ref": urn("task", "ABC-0001"), "reason": "not needed"}]);
    fixture.submit(child).await?;
    fixture
        .ok(ANSWER, pick("reply-2", "ACT-0002", &["approve"]))
        .await?;
    Ok(())
}
