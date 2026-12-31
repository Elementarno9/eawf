//! What an answer starts happens once: a hub that stopped between a record
//! and the next one finishes at its next start, and an effect that cannot
//! take place leaves the question waiting or, once sealed, one notice.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_hub::idempotency::stamp;
use eawf_hub::notice::{self, Cause};
use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::question::QuestionStatus;
use eawf_model::question_read::QuestionAnswerParams;
use eawf_model::status::PlanRevisionStatus;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, EntityRow, PlanSubmitted, RequestStamp, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the main checkout has checked out.
const BRANCH: &str = "feature/parser";

/// The longest a test waits for the store lock of a stopped hub.
const PATIENCE: Duration = Duration::from_secs(20);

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
        let fixture = Self { root, main, hub };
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

    /// Drains the hub and puts a new one in its place, which recovers the
    /// repository as a started hub does.
    async fn restart(self) -> Result<Self, Box<dyn Error>> {
        let Self {
            root,
            main,
            hub: stopped,
        } = self;
        stopped.repos.drain().await;
        let hub = hub(&fs::canonicalize(root.path())?)?;
        let fixture = Self { root, main, hub };
        fixture.state().await?;
        eawf_hub::recovery::at_boot(&fixture.hub).await;
        Ok(fixture)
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

    /// Files the DRAFT Task ABC-0002, which the first plan promotes.
    async fn draft(&self) -> TestResult {
        let params = json!({
            "urn": urn("task", "ABC-0002"),
            "expected_revision": 0,
            "idempotency_key": "create-draft",
            "actor": "operator:OP-0007",
            "spec": {"key": "ABC-0002", "title": "t", "intent": "i"},
        });
        self.ok("domain.task.create", params).await.map(drop)
    }

    async fn plan_status(&self, key: &str) -> Result<Option<PlanRevisionStatus>, Box<dyn Error>> {
        let state = self.state().await?;
        Ok(state.read(|index| index.plan(key).map(|(_, status)| status)))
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

    /// The notices of the inbox.
    async fn notices(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let inbox = self
            .ok("projection.read", json!({"route": "attention"}))
            .await?;
        let rows = inbox["rows"].as_array().ok_or("no rows")?;
        Ok(rows
            .iter()
            .filter(|row| row["collection"] == "notice")
            .cloned()
            .collect())
    }

    /// Writes `body` as a hub does that stops right after it.
    async fn write(&self, body: Body) -> TestResult {
        let actor = "hub".to_owned();
        let state = self.state().await?;
        state.submit(NewRecord { actor, body })?.await?;
        Ok(())
    }

    /// Submits the first plan and seals its approval without the apply, as
    /// a hub that stops between the two leaves it.
    async fn seal_without_the_effect(&self) -> TestResult {
        self.submit(first_plan()).await?;
        self.seal_set("QSET-0001").await
    }

    /// Files the notice that the approved plan `key` is not applied.
    async fn notice(&self, key: &str) -> TestResult {
        let about = urn("plan-revision", key).parse()?;
        let state = self.state().await?;
        notice::file(&state, Cause::EffectNotRun, Some(about), "left".to_owned()).await?;
        Ok(())
    }

    /// Writes the record that seals the approval the set `key` asks for with
    /// the answer [`approve`] sends.
    async fn seal_set(&self, key: &str) -> TestResult {
        let state = self.state().await?;
        let mut opened = state
            .read(|index| index.question_sets().get(key).cloned())
            .ok_or("no plan question")?;
        let mut sent = approve();
        sent["cwd"] = json!(self.main);
        let sent: QuestionAnswerParams = serde_json::from_value(sent)?;
        opened.request = stamp(ANSWER, "reply-1", &serde_json::to_value(sent)?)?;
        let question = &mut opened.questions[0];
        question.status = QuestionStatus::Sealed;
        question.resolution = Some(serde_json::from_value(json!({
            "by": "operator",
            "principal": "OP-0007",
            "policy": null,
            "option_ids": ["approve"],
            "added_options": [],
            "via": "direct",
            "channel": "cli",
            "shown": {"explanation": "none", "display": "none"},
            "decision_digest": opened.request.digest,
            "at": "2026-01-02T00:00:00Z",
        }))?);
        self.write(Body::QuestionSet(Box::new(opened))).await
    }
}

fn hub(home: &Path) -> Result<Arc<Hub>, Box<dyn Error>> {
    let instance = Instance::parse("test-effect")?;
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

/// The record that files the QUEUED Run RUN-00000001 of ABC-0002.
fn run_created() -> Result<Body, Box<dyn Error>> {
    let created = json!({
        "request": RequestStamp::new("domain.task.dispatch", "dispatch", &Value::Null)?,
        "entity": {"kind": "run", "row": {
            "key": "RUN-00000001",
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
    Ok(Body::EntityCreated(serde_json::from_value(created)?))
}

/// The record that moves RUN-00000001 to `status`.
fn run_moved(status: &str) -> Result<Body, Box<dyn Error>> {
    let moved = json!({"run": "RUN-00000001", "status": status});
    Ok(Body::RunStatus(serde_json::from_value(moved)?))
}

/// The answer that approves the first plan.
fn approve() -> Value {
    pick("reply-1", "ACT-0001", &["approve"])
}

/// The request that applies the first plan.
fn apply() -> Value {
    json!({"key": "PRV-0001", "expected_revision": 1, "idempotency_key": "apply"})
}

/// A child of the first plan with its own Batch and Task.
fn child(key: &str) -> Value {
    plan(
        key,
        Some("PRV-0001"),
        &["BAT-0003"],
        vec![task("ABC-0004", "BAT-0003", "P1", &[])],
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_boot_opens_the_question_a_stopped_submit_left_out() -> TestResult {
    let fixture = Fixture::new().await?;
    let request = submission(first_plan());
    fixture
        .write(Body::PlanSubmitted(PlanSubmitted {
            request: RequestStamp::new(SUBMIT, "submit", &Value::Null)?,
            status: PlanRevisionStatus::Validated,
            proposal: serde_json::from_value(request["proposal"].clone())?,
        }))
        .await?;
    assert_eq!(fixture.lines("question.set")?, 0);

    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("question.set")?, 1);
    let question = &fixture.read("QSET-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated),
        "a start approves nothing"
    );
    fixture
        .ok(ANSWER, pick("reply-1", "ACT-0001", &["approve"]))
        .await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_boot_applies_a_sealed_approval_once() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seal_without_the_effect().await?;
    assert_eq!(fixture.lines("plan.applied")?, 0);

    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Applied)
    );
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_that_cannot_happen_seals_nothing() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    git(&fixture.main, &["checkout", "--quiet", "--detach"])?;
    let (_, text) = fixture.refused(ANSWER, approve()).await?;
    assert!(
        text.contains("detached") || text.contains("branch"),
        "{text}"
    );
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");
    assert_eq!(question["resolution"], Value::Null);

    git(&fixture.main, &["checkout", "--quiet", BRANCH])?;
    fixture.ok(ANSWER, approve()).await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_impossible_at_boot_files_one_notice_and_apply_retries() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seal_without_the_effect().await?;
    git(&fixture.main, &["checkout", "--quiet", "--detach"])?;

    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("plan.applied")?, 0);
    let notices = fixture.notices().await?;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(fixture.lines("notice")?, 1, "a second start adds no record");
    assert_eq!(notices[0]["facts"]["code"], "effect_not_run");
    let text = notices[0]["title"].as_str().unwrap_or_default();
    assert!(
        text.contains("branch") && text.contains("eawf plan apply PRV-0001"),
        "{text}"
    );
    fixture.refused(APPLY, apply()).await?;

    git(&fixture.main, &["checkout", "--quiet", BRANCH])?;
    let applied = fixture.ok(APPLY, apply()).await?;
    assert_eq!(applied["result"]["replayed"], false);
    assert_eq!(fixture.lines("plan.applied")?, 1);
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_happens_when_the_same_answer_is_sent_again() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seal_without_the_effect().await?;
    let answer = fixture.ok(ANSWER, approve()).await?;
    assert_eq!(answer["replayed"], true);
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_needs_the_question_of_this_very_plan() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    let state = fixture.state().await?;
    let mut other = state
        .read(|index| index.question_sets().get("QSET-0001").cloned())
        .ok_or("no plan question")?;
    drop(state);
    // A question about another content under the key of the plan.
    other.questions[0].bound_digest = Some(other.request.digest.clone());
    fixture.write(Body::QuestionSet(Box::new(other))).await?;
    for option in ["approve", "cancel"] {
        let request = pick("reply-1", "ACT-0001", &[option]);
        let (code, text) = fixture.refused(ANSWER, request).await?;
        assert_eq!(code, "transition_guard_failed", "{option}: {text}");
        assert!(text.contains("is not the plan"), "{option}: {text}");
    }
    // Sealed all the same, it applies nothing.
    fixture.seal_set("QSET-0001").await?;
    fixture.refused(APPLY, apply()).await?;

    let again = fixture.submit(first_plan()).await?;
    assert_eq!(again["result"]["question"], "QSET-0002");
    let approve = pick("reply-2", "ACT-0002", &["approve"]);
    fixture.ok(ANSWER, approve).await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_notice_clears_once_the_plan_is_applied() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture.ok(ANSWER, approve()).await?;
    fixture.notice("PRV-0001").await?;
    let applied = fixture.ok(APPLY, apply()).await?;
    assert_eq!(applied["result"]["replayed"], true);
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());

    fixture.notice("PRV-0001").await?;
    let fixture = fixture.restart().await?;
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_notice_clears_for_a_replaced_plan_and_stays_for_an_owed_one() -> TestResult
{
    let fixture = Fixture::new().await?;
    fixture.seal_without_the_effect().await?;
    fixture.notice("PRV-0001").await?;
    // An unrelated submit leaves the notice of a plan that is still owed.
    let mut other = first_plan();
    other["key"] = json!("PRV-0009");
    other["body"]["milestone_urn"] = json!(urn("milestone", "MLS-0009"));
    other["body"]["milestone"]["key"] = json!("MLS-0009");
    fixture.submit(other).await?;
    assert_eq!(fixture.notices().await?.len(), 1);

    fixture.submit(child("PRV-0002")).await?;
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());

    // The hub that filed the child stopped before it cleared the notice.
    fixture.notice("PRV-0001").await?;
    let fixture = fixture.restart().await?;
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    let (code, _) = fixture.refused(APPLY, apply()).await?;
    assert_eq!(code, "illegal_transition");
    assert_eq!(
        fixture.lines("plan.applied")?,
        0,
        "the approval of a replaced plan does nothing"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_notice_survives_the_repeated_submit_of_an_older_sibling() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.submit(first_plan()).await?;
    fixture.ok(ANSWER, approve()).await?;
    fixture.submit(child("PRV-0002")).await?;
    fixture.submit(child("PRV-0003")).await?;
    fixture.seal_set("QSET-0003").await?;
    fixture.notice("PRV-0003").await?;
    let again = fixture.submit(child("PRV-0002")).await?;
    assert_eq!(again["result"]["replayed"], true);
    assert_eq!(fixture.notices().await?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_boot_files_a_notice_for_a_plan_it_cannot_ask_about() -> TestResult {
    let fixture = Fixture::new().await?;
    let mut proposal = first_plan();
    proposal["body"]["milestone"]["primary_track_ref"] = json!(urn("track", "TRK-LATER"));
    fixture
        .write(Body::PlanSubmitted(PlanSubmitted {
            request: RequestStamp::new(SUBMIT, "submit", &Value::Null)?,
            status: PlanRevisionStatus::Validated,
            proposal: serde_json::from_value(proposal)?,
        }))
        .await?;
    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("question.set")?, 0);
    let notices = fixture.notices().await?;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["facts"]["code"], "plan_not_asked");
    let text = notices[0]["title"].as_str().unwrap_or_default();
    assert!(
        text.contains("TRK-LATER does not exist") && text.contains("names PRV-0001 as its parent"),
        "{text}"
    );
    assert_eq!(fixture.lines("notice")?, 1, "a second start adds no record");

    fixture
        .ok(
            "domain.track.create",
            json!({
                "urn": urn("track", "TRK-LATER"),
                "expected_revision": 0,
                "idempotency_key": "create-later",
                "actor": "operator:OP-0007",
                "spec": {"key": "TRK-LATER", "name": "Later"},
            }),
        )
        .await?;
    let fixture = fixture.restart().await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_waits_for_the_run_of_a_draft_the_sealed_plan_promotes() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.draft().await?;
    fixture.seal_without_the_effect().await?;
    fixture.write(run_created()?).await?;
    // A start ends or requeues a RUNNING Run, and leaves a SUSPENDED one.
    fixture.write(run_moved("RUNNING")?).await?;
    fixture.write(run_moved("SUSPENDED")?).await?;

    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("plan.applied")?, 0);
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated)
    );
    let notices = fixture.notices().await?;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["facts"]["code"], "effect_not_run");
    let text = notices[0]["title"].as_str().unwrap_or_default();
    assert!(
        text.contains("ABC-0002 has the Run RUN-00000001")
            && text.contains("eawf plan apply PRV-0001"),
        "{text}"
    );
    let (code, _) = fixture.refused(APPLY, apply()).await?;
    assert_eq!(code, "transition_guard_failed");
    let cited = fixture
        .call("planning.plan_revision.approve", apply())
        .await?;
    let note = cited["warnings"][0].as_str().unwrap_or_default();
    assert!(
        note.contains("cannot be now: ")
            && note.contains("ABC-0002 has the Run RUN-00000001")
            && !note.contains("submit a new PlanRevision"),
        "{cited}"
    );

    fixture.write(run_moved("CANCELLED")?).await?;
    fixture.ok(APPLY, apply()).await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    assert_eq!(fixture.notices().await?, Vec::<Value>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_seals_nothing_while_a_promoted_draft_has_a_run() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.draft().await?;
    fixture.submit(first_plan()).await?;
    fixture.write(run_created()?).await?;
    let (code, text) = fixture.refused(ANSWER, approve()).await?;
    assert_eq!(code, "transition_guard_failed");
    assert!(text.contains("RUN-00000001 is QUEUED"), "{text}");
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");

    fixture.write(run_moved("CANCELLED")?).await?;
    fixture.ok(ANSWER, approve()).await?;
    assert_eq!(fixture.lines("plan.applied")?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_of_a_child_happens_after_its_milestone_was_renamed() -> TestResult {
    let rename = |title: &str, revision: u32| {
        json!({
            "entity": "MLS-0001",
            "set": {"title": title},
            "expected_revision": revision,
            "idempotency_key": title,
        })
    };
    // The rename comes before the answer, or between the seal and the apply.
    for sealed in [false, true] {
        let fixture = Fixture::new().await?;
        fixture.submit(first_plan()).await?;
        fixture.ok(ANSWER, approve()).await?;
        fixture.submit(child("PRV-0002")).await?;
        let fixture = if sealed {
            fixture.seal_set("QSET-0002").await?;
            fixture.ok("domain.edit", rename("Renamed", 1)).await?;
            fixture.restart().await?
        } else {
            fixture.ok("domain.edit", rename("Renamed", 1)).await?;
            let answer = pick("reply-2", "ACT-0002", &["approve"]);
            fixture.ok(ANSWER, answer).await?;
            fixture
        };
        assert_eq!(
            fixture.plan_status("PRV-0002").await?,
            Some(PlanRevisionStatus::Applied),
            "sealed: {sealed}"
        );
        assert_eq!(fixture.notices().await?, Vec::<Value>::new());
        let state = fixture.state().await?;
        let title = state.read(|index| {
            let mut rows = index.created_rows();
            rows.find_map(|row| match row {
                EntityRow::Milestone(row) => Some(row.title.clone()),
                EntityRow::Track(_)
                | EntityRow::Batch(_)
                | EntityRow::Task(_)
                | EntityRow::Run(_) => None,
            })
        });
        assert_eq!(title.as_deref(), Some("Renamed"), "sealed: {sealed}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_effect_is_not_run_when_it_is_no_longer_the_one_approved() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seal_without_the_effect().await?;
    // The plan was approved with a new Task under this key.
    fixture.draft().await?;

    let fixture = fixture.restart().await?.restart().await?;
    assert_eq!(fixture.lines("plan.applied")?, 0);
    assert_eq!(
        fixture.plan_status("PRV-0001").await?,
        Some(PlanRevisionStatus::Validated)
    );
    let notices = fixture.notices().await?;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(fixture.lines("notice")?, 1, "a second start adds no record");
    assert_eq!(notices[0]["facts"]["code"], "effect_not_run");
    let text = notices[0]["title"].as_str().unwrap_or_default();
    assert!(text.contains("replaces the DRAFT of this key"), "{text}");
    let (code, _) = fixture.refused(APPLY, apply()).await?;
    assert_eq!(code, "transition_guard_failed");
    let cited = fixture
        .call("planning.plan_revision.approve", apply())
        .await?;
    assert_eq!(cited["status"], "ok", "{cited}");
    let warnings = cited["warnings"].as_array().ok_or("no warnings")?;
    assert_eq!(warnings.len(), 1, "{cited}");
    let note = warnings[0].as_str().unwrap_or_default();
    for part in [
        "PRV-0001 is not applied and cannot be now: ",
        "replaces the DRAFT of this key",
        "; submit a new PlanRevision that names PRV-0001 as its parent",
    ] {
        assert!(note.contains(part), "{note}");
    }
    assert!(!note.contains("eawf plan apply"), "{note}");
    assert_eq!(fixture.lines("plan.applied")?, 0);
    Ok(())
}
