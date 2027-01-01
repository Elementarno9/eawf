//! Sealing an answer: a client opens only choices, an approval is answered
//! only on its own option, whatever does not fit the question changes
//! nothing, and an answer may cover several options and several questions.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::ops::Call;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The branch the main checkout has checked out.
const BRANCH: &str = "feature/parser";

const SUBMIT: &str = "planning.plan_revision.submit";
const ANSWER: &str = "question.answer";
const OPEN: &str = "question.open";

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
    let instance = Instance::parse("test-seal")?;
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

/// A waiting fork `key` with three options, `a` recommended, that a bulk
/// answer may cover and that depends on the option `a` of `depends_on`.
fn fork(key: &str, depends_on: &[&str]) -> Value {
    let option = |id: &str, recommended: bool| {
        json!({
            "id": id,
            "label": format!("Take {id}"),
            "effect": "choose",
            "consequence": format!("{id} is taken"),
            "cost": "none",
            "recommended": recommended,
            "recommended_reason": recommended.then_some("it fits"),
            "overrides": [],
            "display": [],
            "origin": "asker",
        })
    };
    let depends_on: Vec<Value> = depends_on
        .iter()
        .map(|key| json!({"question": key, "any_of": ["a"]}))
        .collect();
    json!({
        "key": key,
        "revision": 1,
        "kind": "fork",
        "gate": "fork",
        "protected": false,
        "subject_ref": urn("track", "TRK-CORE"),
        "bound_digest": null,
        "header": "Parser",
        "question": "Which form does the parser read?",
        "explanation": {"summary": "The parser reads one form.", "terms": []},
        "select": "single",
        "options": [option("a", true), option("b", false), option("c", false)],
        "allow_custom": false,
        "allow_note": true,
        "depends_on": depends_on,
        "bulk_eligible": true,
        "display": [],
        "on_seal": {"variant": "None"},
        "status": "WAITING",
        "resolution": null,
    })
}

/// The request that opens the set of `questions` under the idempotency key
/// `key`.
fn opening(key: &str, questions: &[Value]) -> Value {
    let keys: Vec<&Value> = questions.iter().map(|question| &question["key"]).collect();
    json!({
        "idempotency_key": key,
        "set": {
            "key": "QSET-0001",
            "revision": 1,
            "title": "Choose the form",
            "scope_ref": urn("track", "TRK-CORE"),
            "asked_by": {"principal": "ABC-PLANNER", "run": null},
            "questions": keys,
            "bulk": {"all_recommended": true},
        },
        "questions": questions,
    })
}

/// The bulk answer of `key`, a set or a question.
fn bulk(idempotency_key: &str, key: &str) -> Value {
    let request = with(pick(idempotency_key, key, &[]), "option_ids", json!({}));
    with(request, "all_recommended", json!(true))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_with_all_recommended_never_answers_an_approval() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.ok(SUBMIT, submission(first_plan())).await?;
    let state = fixture.state().await?;
    // The set and the question allow all a record can: the kind alone keeps
    // the approval out of a bulk answer.
    let mut opened = state
        .read(|index| index.question_sets().get("QSET-0001").cloned())
        .ok_or("no plan question")?;
    opened.set.bulk.all_recommended = true;
    opened.questions[0].bulk_eligible = true;
    opened.questions[0].options[0].recommended = true;
    opened.questions[0].options[0].recommended_reason = Some("it is ready".to_owned());
    let actor = "hub".to_owned();
    let body = Body::QuestionSet(Box::new(opened));
    state.submit(NewRecord { actor, body })?.await?;

    for (request, key) in [("bulk-1", "QSET-0001"), ("bulk-2", "ACT-0001")] {
        let answer = fixture.ok(ANSWER, bulk(request, key)).await?;
        assert_eq!(answer["resolutions"], json!([]), "{answer}");
    }
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "WAITING");
    assert_eq!(fixture.lines("plan.applied")?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_of_an_approval_or_an_effect_cannot_be_opened_by_a_client() -> TestResult {
    let fixture = Fixture::new().await?;
    let apply = json!({"variant": "ApplyPlan", "plan": "PRV-0001"});
    let login = json!({"variant": "SetLogin", "provider": "claude", "value": ""});
    let approval = with(fork("ACT-0001", &[]), "bulk_eligible", json!(false));
    let approval = with(approval, "kind", json!("approval"));
    for question in [
        approval.clone(),
        with(approval, "on_seal", apply.clone()),
        with(fork("ACT-0001", &[]), "on_seal", apply),
        with(fork("ACT-0001", &[]), "on_seal", login),
    ] {
        // Beside a question a client may ask, the set is refused whole.
        let questions = [fork("ACT-0002", &[]), question];
        let (code, text) = fixture.refused(OPEN, opening("open-1", &questions)).await?;
        assert_eq!(code, "usage_error", "{text}");
        assert!(text.contains("ACT-0001"), "{text}");
    }
    fixture
        .ok(OPEN, opening("open-1", &[fork("ACT-0001", &[])]))
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_refuses_an_answer_that_does_not_fit_and_a_second_one() -> TestResult {
    let fixture = Fixture::new().await?;
    let questions = [fork("ACT-0001", &[]), fork("ACT-0002", &["ACT-0001"])];
    fixture.ok(OPEN, opening("open-1", &questions)).await?;
    let base = || pick("reply-1", "ACT-0001", &["b"]);
    let silent = with(fork("ACT-0001", &[]), "allow_note", json!(false));
    fixture.ok(OPEN, opening("open-2", &[silent])).await?;
    let cases = [
        (
            with(base(), "expected_revision", json!(2)),
            "revision_conflict",
            "revision 1",
        ),
        (
            pick("reply-1", "ACT-0001", &["d"]),
            "usage_error",
            "valid values: a, b, c",
        ),
        (
            pick("reply-1", "ACT-0001", &[]),
            "usage_error",
            "exactly one option, not 0",
        ),
        (
            pick("reply-1", "ACT-0001", &["a", "b"]),
            "usage_error",
            "exactly one option, not 2",
        ),
        (
            pick("reply-1", "ACT-0002", &["a"]),
            "usage_error",
            "only once ACT-0001 is answered with a",
        ),
        (
            with(
                pick("reply-1", "ACT-0003", &["a"]),
                "note",
                json!({"ACT-0003": "why"}),
            ),
            "usage_error",
            "takes no note",
        ),
        (
            with(base(), "option_ids", json!({"ACT-0002": ["a"]})),
            "usage_error",
            "ACT-0002 is not a question of ACT-0001",
        ),
        (
            with(base(), "key", json!("QSET-0009")),
            "identity_not_found",
            "QSET-0009",
        ),
    ];
    for (request, code, names) in cases {
        let (refused, text) = fixture.refused(ANSWER, request.clone()).await?;
        assert_eq!(refused, code, "{request}: {text}");
        assert!(text.contains(names), "{request}: {text}");
    }
    fixture.ok(ANSWER, base()).await?;
    let (code, text) = fixture
        .refused(ANSWER, pick("reply-2", "ACT-0001", &["a"]))
        .await?;
    assert_eq!(code, "illegal_transition");
    assert!(text.contains("b by OP-0007"), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_of_a_multi_select_fork_keeps_the_picked_options_and_the_note() -> TestResult
{
    let fixture = Fixture::new().await?;
    let mut question = fork("ACT-0001", &[]);
    question["select"] = json!("multi");
    question["min_select"] = json!(1);
    question["max_select"] = json!(2);
    fixture.ok(OPEN, opening("open-1", &[question])).await?;
    for (options, names) in [
        (&[][..], "1 to 2 options, not 0"),
        (&["a", "b", "c"][..], "1 to 2 options, not 3"),
        (&["b", "b"][..], "picked twice"),
    ] {
        let (code, text) = fixture
            .refused(ANSWER, pick("reply-1", "ACT-0001", options))
            .await?;
        assert_eq!(code, "usage_error");
        assert!(text.contains(names), "{text}");
    }
    let request = with(
        pick("reply-1", "ACT-0001", &["c", "a"]),
        "note",
        json!({"ACT-0001": "both are read"}),
    );
    let answer = fixture.ok(ANSWER, request).await?;
    let question = &fixture.read("ACT-0001").await?["questions"][0];
    assert_eq!(question["status"], "SEALED");
    assert_eq!(question["resolution"], answer["resolutions"][0]);
    assert_eq!(question["resolution"]["option_ids"], json!(["c", "a"]));
    assert_eq!(question["resolution"]["note"], "both are read");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_in_bulk_covers_what_applies_and_keeps_the_direct_picks() -> TestResult {
    let fixture = Fixture::new().await?;
    let questions = [
        fork("ACT-0001", &[]),
        fork("ACT-0002", &["ACT-0001"]),
        with(fork("ACT-0003", &[]), "bulk_eligible", json!(false)),
        fork("ACT-0004", &[]),
        fork("ACT-0005", &["ACT-0004"]),
    ];
    fixture.ok(OPEN, opening("open-1", &questions)).await?;
    let request = with(
        bulk("reply-1", "QSET-0001"),
        "option_ids",
        json!({"ACT-0004": ["b"]}),
    );
    let answer = fixture.ok(ANSWER, request.clone()).await?;
    let view = fixture.read("QSET-0001").await?;
    let sealed: Vec<(&Value, &Value, &Value)> = view["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|question| {
            let answer = &question["resolution"];
            (
                &question["status"],
                &answer["option_ids"][0],
                &answer["via"],
            )
        })
        .collect();
    let none = &Value::Null;
    assert_eq!(
        sealed,
        [
            (&json!("SEALED"), &json!("a"), &json!("bulk")),
            (&json!("SEALED"), &json!("a"), &json!("bulk")),
            (&json!("WAITING"), none, none),
            (&json!("SEALED"), &json!("b"), &json!("direct")),
            // Its question was answered with another option.
            (&json!("WAITING"), none, none),
        ]
    );
    assert_eq!(fixture.lines("question.set")?, 2, "one record seals all");
    let again = fixture.ok(ANSWER, request).await?;
    assert_eq!(again["replayed"], true);
    assert_eq!(again["resolutions"], answer["resolutions"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_seal_takes_a_dependency_answered_in_the_same_request() -> TestResult {
    let fixture = Fixture::new().await?;
    let questions = [fork("ACT-0001", &[]), fork("ACT-0002", &["ACT-0001"])];
    fixture.ok(OPEN, opening("open-1", &questions)).await?;
    let request = with(
        pick("reply-1", "QSET-0001", &[]),
        "option_ids",
        json!({"ACT-0001": ["a"], "ACT-0002": ["c"]}),
    );
    let answer = fixture.ok(ANSWER, request).await?;
    assert_eq!(answer["resolutions"].as_array().map(Vec::len), Some(2));
    assert_eq!(fixture.read("QSET-0001").await?["done"], true);
    Ok(())
}
