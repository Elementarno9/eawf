//! `question.open` files one `question.set` record under the keys the hub
//! gives, replays a repeat under its idempotency key and `question.read`
//! answers the set open; a notice the hub files shows in the `attention`
//! route once per cause and subject, as last filed.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::notice::{self, Cause};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::keys::TaskKey;
use eawf_model::status::TaskStatus;
use eawf_model::urn::Urn;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The project code of the test repository.
const CODE: &str = "QOPEN";

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-qopen")?,
    })
}

fn git_init(dir: &Path) -> TestResult {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["init", "--quiet", "--initial-branch=main"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err("git init failed".into())
    }
}

/// One registered managed repository and the hub serving it.
struct Fixture {
    _root: TempDir,
    repo: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let repo = base.join("repo");
        let home = base.join("home");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(repo.join(".ea").join("state"))?;
        let layout = Repo {
            main_root: repo.clone(),
            class: Class::Managed,
        };
        fs::write(
            layout.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{CODE}\"\n"),
        )?;
        let mut log = Log::open(&layout, CODE.parse()?, writer_info()?, |_| {})?;
        log.append(NewRecord {
            actor: "operator:OP-0001".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: format!("{CODE}-0001").parse::<TaskKey>()?,
                status: TaskStatus::Planned,
                request: None,
            }),
        })?;
        drop(log);
        git_init(&repo)?;
        let common_dir = repo.join(".git");
        let entry = RepoEntry {
            code: CODE.parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: repo.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [(CODE.to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-qopen")?;
        let hub = Arc::new(Hub::new(HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(Settings::new(writer_info()?)),
            RegistryTask::load(Identity::running(instance, home)),
        )));
        Ok(Self {
            _root: root,
            repo,
            hub,
        })
    }

    fn cwd(&self) -> String {
        self.repo.display().to_string()
    }

    /// Sends `method` with `params` and returns the whole answer frame.
    async fn call(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = answer(&self.hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        Ok(serde_json::from_str(&reply)?)
    }

    /// Sends `method` and returns its result, failing on an error frame or
    /// a refused result.
    async fn result(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let reply = self.call(method, params).await?;
        let result = reply
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{method} answered {reply}"))?;
        if result.get("status") == Some(&json!("refused")) {
            return Err(format!("{method} refused: {result}").into());
        }
        Ok(result)
    }

    /// Returns the `question.set` lines of the repository's log.
    fn question_set_lines(&self) -> Result<usize, Box<dyn Error>> {
        let layout = Repo {
            main_root: self.repo.clone(),
            class: Class::Managed,
        };
        let mut pending = vec![layout.runtime(RuntimeKind::Log)?];
        let mut count = 0;
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    count += fs::read_to_string(&path)?
                        .lines()
                        .filter(|line| line.contains("\"kind\":\"question.set\""))
                        .count();
                }
            }
        }
        Ok(count)
    }

    /// Returns the rows of the `attention` route of kind `notice`.
    async fn notice_rows(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let projection = self
            .result(
                "projection.read",
                json!({"route": "attention", "cwd": self.cwd()}),
            )
            .await?;
        Ok(projection
            .get("rows")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("no rows in {projection}"))?
            .iter()
            .filter(|row| row.get("collection") == Some(&json!("notice")))
            .cloned()
            .collect())
    }
}

/// A question keyed `key` about Task 0141, waiting, depending on the
/// questions `depends_on` names.
fn question(key: &str, depends_on: &[&str]) -> Value {
    json!({
        "key": key,
        "revision": 1,
        "kind": "fork",
        "gate": "fork",
        "protected": true,
        "subject_ref": format!("eawf://{CODE}/task/{CODE}-0141"),
        "bound_digest": null,
        "header": "Web access",
        "question": "Let the Run reach the docs host?",
        "explanation": {"summary": "The Run asked for a host its rules do not open.", "terms": []},
        "select": "single",
        "options": [
            {"id": "deny", "label": "Deny", "effect": "choose", "consequence": "the call is refused",
             "cost": "none", "recommended": true, "recommended_reason": "Nothing needs the host yet.",
             "overrides": [], "display": [], "origin": "asker"},
            {"id": "allow_once", "label": "Allow once", "effect": "choose",
             "consequence": "the call goes ahead once", "cost": "none", "recommended": false,
             "overrides": [], "display": [], "origin": "asker"}
        ],
        "allow_custom": false,
        "allow_note": true,
        "depends_on": depends_on
            .iter()
            .map(|key| json!({"question": key, "any_of": ["deny"]}))
            .collect::<Vec<_>>(),
        "bulk_eligible": false,
        "display": [],
        "on_seal": {"variant": "None"},
        "status": "WAITING",
        "resolution": null,
    })
}

/// The `question.open` request of the set of `questions`, under
/// `idempotency_key`, from the repository `cwd`.
fn open_params(cwd: &str, idempotency_key: &str, questions: &[Value]) -> Value {
    let keys: Vec<&Value> = questions.iter().map(|question| &question["key"]).collect();
    json!({
        "cwd": cwd,
        "idempotency_key": idempotency_key,
        "set": {
            "key": "QSET-0099",
            "revision": 1,
            "title": "Grant web access",
            "scope_ref": format!("eawf://{CODE}/task/{CODE}-0141"),
            "asked_by": {"principal": "hub", "run": null},
            "questions": keys,
            "bulk": {"all_recommended": false},
        },
        "questions": questions,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_open_appends_one_set_and_a_repeat_answers_the_first_key() -> TestResult {
    let fixture = Fixture::new()?;
    let params = open_params(&fixture.cwd(), "open-1", &[question("ACT-0099", &[])]);

    let first = fixture.result("question.open", params.clone()).await?;
    assert_eq!(
        first,
        json!({"set_key": "QSET-0001", "questions": ["ACT-0001"], "outcome": "asked", "replayed": false})
    );
    assert_eq!(fixture.question_set_lines()?, 1);

    let repeat = fixture.result("question.open", params).await?;
    assert_eq!(repeat["set_key"], json!("QSET-0001"));
    assert_eq!(repeat["questions"], json!(["ACT-0001"]));
    assert_eq!(repeat["replayed"], json!(true));
    assert_eq!(fixture.question_set_lines()?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_open_set_reads_open_with_its_questions() -> TestResult {
    let fixture = Fixture::new()?;
    let params = open_params(&fixture.cwd(), "open-1", &[question("ACT-0099", &[])]);
    fixture.result("question.open", params).await?;

    let view = fixture
        .result(
            "question.read",
            json!({"cwd": fixture.cwd(), "key": "QSET-0001"}),
        )
        .await?;
    assert_eq!(view["done"], json!(false));
    assert_eq!(view["set"]["key"], json!("QSET-0001"));
    assert_eq!(view["set"]["questions"], json!(["ACT-0001"]));
    let questions = view["questions"].as_array().ok_or("no questions")?;
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0]["key"], json!("ACT-0001"));
    assert_eq!(questions[0]["status"], json!("WAITING"));

    let missing = fixture
        .result(
            "question.read",
            json!({"cwd": fixture.cwd(), "key": "QSET-0002"}),
        )
        .await;
    assert!(
        missing.is_err_and(|error| error.to_string().contains("identity_not_found")),
        "an unopened set key is not found"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_open_gives_the_next_keys_and_rewrites_each_dependency() -> TestResult {
    let fixture = Fixture::new()?;
    fixture
        .result(
            "question.open",
            open_params(&fixture.cwd(), "open-1", &[question("ACT-0099", &[])]),
        )
        .await?;
    let second = fixture
        .result(
            "question.open",
            open_params(
                &fixture.cwd(),
                "open-2",
                &[
                    question("ACT-0050", &[]),
                    question("ACT-0007", &["ACT-0050"]),
                ],
            ),
        )
        .await?;
    assert_eq!(second["set_key"], json!("QSET-0002"));
    assert_eq!(second["questions"], json!(["ACT-0002", "ACT-0003"]));

    let view = fixture
        .result(
            "question.read",
            json!({"cwd": fixture.cwd(), "key": "QSET-0002"}),
        )
        .await?;
    assert_eq!(
        view["questions"][1]["depends_on"],
        json!([{"question": "ACT-0002", "any_of": ["deny"]}])
    );
    assert_eq!(fixture.question_set_lines()?, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_open_refuses_a_reused_key_a_question_not_waiting_and_a_bad_set() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.cwd();
    fixture
        .result(
            "question.open",
            open_params(&cwd, "open-1", &[question("ACT-0099", &[])]),
        )
        .await?;

    let other = open_params(&cwd, "open-1", &[question("ACT-0098", &[])]);
    let reused = fixture.call("question.open", other).await?;
    assert_eq!(reused["result"]["status"], json!("refused"), "{reused}");
    assert_eq!(
        reused["result"]["errors"][0]["code"],
        json!("idempotency_conflict")
    );

    let mut sealed = question("ACT-0099", &[]);
    sealed["status"] = json!("SEALED");
    let not_waiting = fixture
        .call("question.open", open_params(&cwd, "open-2", &[sealed]))
        .await?;
    assert_eq!(
        not_waiting["result"]["errors"][0]["code"],
        json!("schema_validation_failed"),
        "{not_waiting}"
    );

    let cycle = open_params(
        &cwd,
        "open-3",
        &[
            question("ACT-0001", &["ACT-0002"]),
            question("ACT-0002", &["ACT-0001"]),
        ],
    );
    let cycled = fixture.call("question.open", cycle).await?;
    assert_eq!(
        cycled["result"]["errors"][0]["code"],
        json!("question_set_cycle"),
        "{cycled}"
    );

    let empty = open_params(&cwd, "open-4", &[]);
    let empty = fixture.call("question.open", empty).await?;
    assert_eq!(
        empty["result"]["errors"][0]["code"],
        json!("schema_validation_failed"),
        "{empty}"
    );

    let no_key = fixture
        .call(
            "question.open",
            json!({"cwd": cwd, "set": {}, "questions": []}),
        )
        .await?;
    assert_eq!(no_key["error"]["code"], json!(-32602), "{no_key}");
    assert_eq!(fixture.question_set_lines()?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_open_refuses_a_set_its_record_could_not_hold() -> TestResult {
    let fixture = Fixture::new()?;
    let mut long = question("ACT-0099", &[]);
    long["options"][0]["consequence"] = json!("c".repeat(262_144));
    let refused = fixture
        .call(
            "question.open",
            open_params(&fixture.cwd(), "open-1", &[long]),
        )
        .await?;
    let error = &refused["result"]["errors"][0];
    assert_eq!(error["code"], json!("schema_validation_failed"));
    assert_eq!(error["entity_ref"], json!("QSET-0001"));
    assert_eq!(fixture.question_set_lines()?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_filed_twice_for_one_subject_shows_once_with_the_second_text() -> TestResult {
    let fixture = Fixture::new()?;
    assert_eq!(fixture.notice_rows().await?, Vec::<Value>::new());

    let state = repo_for(&fixture.hub, &fixture.repo)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    let waiting: Urn = format!("eawf://{CODE}/run/RUN-00000042").parse()?;
    let other: Urn = format!("eawf://{CODE}/run/RUN-00000043").parse()?;
    let cause = Cause::AdmissionWaiting;
    notice::file(
        &state,
        cause,
        Some(waiting.clone()),
        "waited 10 minutes".to_owned(),
    )
    .await?;
    notice::file(
        &state,
        cause,
        Some(waiting.clone()),
        "waited 20 minutes".to_owned(),
    )
    .await?;
    notice::file(
        &state,
        cause,
        Some(other.clone()),
        "waited 10 minutes".to_owned(),
    )
    .await?;

    let rows = fixture.notice_rows().await?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let first = rows
        .iter()
        .find(|row| row["key"] == json!(notice::key(cause, Some(&waiting))))
        .ok_or("no notice row for RUN-00000042")?;
    assert_eq!(first["title"], json!("waited 20 minutes"));
    assert_eq!(first["facts"]["code"], json!("admission_waiting"));
    assert_eq!(first["facts"]["subject"], json!(waiting.to_string()));
    assert_eq!(first["status"]["value"], json!("open"));
    let beside = rows
        .iter()
        .find(|row| row["key"] == json!(notice::key(cause, Some(&other))))
        .ok_or("no notice row for RUN-00000043")?;
    assert_eq!(beside["title"], json!("waited 10 minutes"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_without_a_subject_is_keyed_by_its_cause_alone() -> TestResult {
    let fixture = Fixture::new()?;
    let state = repo_for(&fixture.hub, &fixture.repo)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    let text = "the hub restarted; resumed 1 Run".to_owned();
    notice::file(&state, Cause::HubRestarted, None, text.clone()).await?;

    let rows = fixture.notice_rows().await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["key"], json!("hub_restarted"));
    assert_eq!(rows[0]["title"], json!(text));
    assert_eq!(rows[0]["facts"], json!({"code": "hub_restarted"}));
    Ok(())
}
