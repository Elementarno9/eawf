//! `question.answer` writes the picked login into the user file and seals
//! the login question under the operator identity of that file; whatever it
//! refuses changes neither.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::keys::TaskKey;
use eawf_model::question::login_question;
use eawf_model::status::TaskStatus;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The project code of the test repository.
const CODE: &str = "QANS";

/// A user file with a comment, the operator and another setting, as the
/// operator may have written it.
const USER: &str = "# my settings\nschema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0007\" # me\n\n[accounts.codex]\nauth = \"api_key\"\n";

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-qans")?,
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

/// One registered managed repository and the hub serving it, whose user
/// file is the test's own.
struct Fixture {
    _root: TempDir,
    repo: PathBuf,
    user: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    /// The hub over the user file `text`; `None` leaves the file out.
    fn new(text: Option<&str>) -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let base = fs::canonicalize(root.path())?;
        let repo = base.join("repo");
        let home = base.join("home");
        let user = base.join("config").join("config.toml");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(base.join("config"))?;
        if let Some(text) = text {
            fs::write(&user, text)?;
        }
        let layout = Repo {
            main_root: repo.clone(),
            class: Class::Managed,
        };
        if let Some(folder) = layout.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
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
        let instance = Instance::parse("test-qans")?;
        let mut parts = HubParts::new(
            PeerIdentity::Uid(0),
            Repos::new(Settings::new(writer_info()?)),
            RegistryTask::load(Identity::running(instance, home)),
        );
        parts.workers.user_config.clone_from(&user);
        Ok(Self {
            _root: root,
            repo,
            user,
            hub: Arc::new(Hub::new(parts)),
        })
    }

    /// Sends `method` with `params` from the repository and returns the
    /// whole answer frame.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.repo);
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
        match reply.get("result") {
            Some(result) if result["status"] != "refused" => Ok(result.clone()),
            _ => Err(format!("{method} answered {reply}").into()),
        }
    }

    /// Opens the login question; `change` edits it first.
    async fn open(&self, key: &str, change: impl FnOnce(&mut Value)) -> TestResult {
        let (set, question) = login_question("claude.ai").map_err(|error| error.message)?;
        let mut question = json!(question);
        change(&mut question);
        self.result(
            "question.open",
            json!({"idempotency_key": key, "set": set, "questions": [question]}),
        )
        .await?;
        Ok(())
    }

    /// Reads the set or question `key`.
    async fn read(&self, key: &str) -> Result<Value, Box<dyn Error>> {
        self.result("question.read", json!({"key": key})).await
    }

    /// The code of the refusal of `params`, which must leave the user file
    /// and the question's status as they are.
    async fn refused(&self, params: Value) -> Result<(String, String), Box<dyn Error>> {
        let before = (self.settings(), self.read("QSET-0001").await?);
        let reply = self.call(ANSWER, params).await?;
        let error = &reply["result"]["errors"][0];
        assert_eq!(
            before,
            (self.settings(), self.read("QSET-0001").await?),
            "{reply}"
        );
        match (error["code"].as_str(), error["remediation"].as_str()) {
            (Some(code), Some(remediation)) => Ok((
                code.to_owned(),
                format!("{} {remediation}", error["message"]),
            )),
            _ => Err(format!("no refusal: {reply}").into()),
        }
    }

    /// The text of the user file; `None` when it is absent.
    fn settings(&self) -> Option<String> {
        fs::read_to_string(&self.user).ok()
    }

    /// Returns the `question.set` lines of the repository's log.
    fn set_lines(&self) -> Result<usize, Box<dyn Error>> {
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
}

/// The operation under test.
const ANSWER: &str = "question.answer";

/// The request that picks `option` for the question `ACT-0001` under the
/// idempotency key `key`.
fn pick(key: &str, option: &str) -> Value {
    json!({
        "key": "ACT-0001",
        "option_ids": {"ACT-0001": [option]},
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_writes_the_login_seals_the_question_and_replays() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    let request = with(
        pick("reply-1", "subscription"),
        "note",
        json!({"ACT-0001": "my plan"}),
    );

    let first = fixture.result(ANSWER, request.clone()).await?;

    assert_eq!(first["set_key"], "QSET-0001");
    assert_eq!(first["replayed"], false);
    assert_eq!(first["jobs"], json!([]));
    let sealed = &first["resolutions"][0];
    assert_eq!(sealed["by"], "operator");
    assert_eq!(sealed["principal"], "OP-0007");
    assert_eq!(sealed["option_ids"], json!(["subscription"]));
    assert_eq!(sealed["note"], "my plan");
    assert_eq!(sealed["channel"], "cli");
    assert_eq!(sealed["via"], "direct");
    assert_eq!(
        fixture.settings(),
        Some(format!(
            "{USER}\n[accounts.claude]\nauth = \"subscription\"\n"
        ))
    );
    let read = fixture.read("QSET-0001").await?;
    assert_eq!(read["done"], true);
    assert_eq!(read["questions"][0]["status"], "SEALED");
    assert_eq!(read["questions"][0]["resolution"], *sealed);
    assert_eq!(
        read["questions"][0]["on_seal"],
        json!({"variant": "SetLogin", "provider": "claude", "value": "subscription"})
    );
    assert_eq!(fixture.set_lines()?, 2);

    // The same request again, as a client sends it that got no answer.
    let again = fixture.result(ANSWER, request).await?;
    assert_eq!(again["replayed"], true);
    assert_eq!(again["resolutions"], first["resolutions"]);
    assert_eq!(fixture.set_lines()?, 2);
    let (code, _) = fixture.refused(pick("reply-1", "none")).await?;
    assert_eq!(code, "idempotency_conflict");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_replaces_the_login_the_user_file_names() -> TestResult {
    let user = format!("{USER}\n[accounts.claude]\nauth = \"subscription\" # the plan\n");
    let fixture = Fixture::new(Some(&user))?;
    fixture.open("open-1", |_| {}).await?;
    fixture.result(ANSWER, pick("reply-1", "none")).await?;
    assert_eq!(
        fixture.settings(),
        Some(user.replace("\"subscription\"", "\"none\""))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_refuses_what_it_cannot_seal_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    let base = || pick("reply-1", "api_key");
    let cases = [
        (
            with(base(), "expected_revision", json!(2)),
            "revision_conflict",
            "revision 1",
        ),
        (
            with(base(), "key", json!("ACT-0044")),
            "identity_not_found",
            "eawf question list",
        ),
        (pick("reply-1", "bedrock"), "usage_error", "api_key"),
        (pick("reply-1", "ACT-0001=none"), "usage_error", "api_key"),
        (
            with(base(), "option_ids", json!({"ACT-0001": []})),
            "usage_error",
            "one option",
        ),
        (
            with(base(), "option_ids", json!({"ACT-0001": ["none", "none"]})),
            "usage_error",
            "one option",
        ),
        (
            with(base(), "option_ids", json!({"ACT-0002": ["none"]})),
            "usage_error",
            "ACT-0002",
        ),
        (
            with(base(), "option_ids", json!({})),
            "usage_error",
            "--pick",
        ),
        (
            with(base(), "note", json!({"ACT-0002": "why"})),
            "usage_error",
            "ACT-0002",
        ),
        (
            with(base(), "note", json!({"ACT-0001": "n".repeat(2001)})),
            "schema_validation_failed",
            "2000",
        ),
        (
            with(base(), "added_options", json!({"ACT-0001": ["Bedrock"]})),
            "usage_error",
            "not built",
        ),
        (
            with(base(), "except", json!(["ACT-0001"])),
            "usage_error",
            "not built",
        ),
        (
            with(base(), "channel", json!("claude_ask")),
            "usage_error",
            "not built",
        ),
    ];
    for (params, code, names) in cases {
        let (refused, text) = fixture.refused(params.clone()).await?;
        assert_eq!(refused, code, "{params}: {text}");
        assert!(text.contains(names), "{params}: {text}");
    }
    assert_eq!(fixture.set_lines()?, 1);
    // No refusal used the key up.
    fixture.result(ANSWER, base()).await?;

    let (code, text) = fixture.refused(pick("reply-2", "none")).await?;
    assert_eq!(code, "illegal_transition", "{text}");
    assert!(
        text.contains("api_key") && text.contains("OP-0007"),
        "{text}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_refuses_a_request_of_an_agent_session() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    let request = with(pick("reply-1", "none"), "agent_session", json!(true));
    let reply = fixture.call(ANSWER, request).await?;
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert_eq!(fixture.settings().as_deref(), Some(USER));
    assert_eq!(fixture.read("QSET-0001").await?["done"], false);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_refuses_a_question_of_another_gate() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture
        .open("open-1", |question| {
            question["gate"] = json!("fork");
            question["on_seal"] = json!({"variant": "None"});
        })
        .await?;
    let (code, text) = fixture.refused(pick("reply-1", "none")).await?;
    assert_eq!(code, "usage_error");
    assert!(text.contains("login question"), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_needs_the_user_file_and_its_operator() -> TestResult {
    let nobody = "schema_version = \"2.0\"\n";
    for text in [None, Some(nobody)] {
        let fixture = Fixture::new(text)?;
        fixture.open("open-1", |_| {}).await?;
        let (code, said) = fixture.refused(pick("reply-1", "none")).await?;
        assert_eq!(code, "acceptance_resolver_not_operator", "{said}");
        assert!(said.contains("eawf setup --answer config=create"), "{said}");
    }
    let fixture = Fixture::new(Some("schema_version = \"2.0\"\nbogus = 1\n"))?;
    fixture.open("open-1", |_| {}).await?;
    let (_, said) = fixture.refused(pick("reply-1", "none")).await?;
    assert!(said.contains("eawf config check"), "{said}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_seals_nothing_while_the_user_file_cannot_be_written() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    // A folder in the place of the new text stops the write on every system.
    let staged = fixture.user.with_file_name("config.toml.eawf-new");
    fs::create_dir(&staged)?;

    let reply = fixture.call(ANSWER, pick("reply-1", "none")).await?;

    assert!(reply["error"].is_object(), "{reply}");
    assert_eq!(fixture.settings().as_deref(), Some(USER));
    assert_eq!(fixture.set_lines()?, 1);
    assert_eq!(fixture.read("QSET-0001").await?["done"], false);

    fs::remove_dir(&staged)?;
    let sealed = fixture.result(ANSWER, pick("reply-1", "none")).await?;
    assert_eq!(sealed["replayed"], false);
    assert_eq!(fixture.read("QSET-0001").await?["done"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_finishes_a_reply_that_stopped_before_the_seal() -> TestResult {
    // What a hub that died between the two steps leaves behind.
    let written = format!("{USER}\n[accounts.claude]\nauth = \"none\"\n");
    let fixture = Fixture::new(Some(&written))?;
    fixture.open("open-1", |_| {}).await?;
    let sealed = fixture.result(ANSWER, pick("reply-1", "none")).await?;
    assert_eq!(sealed["resolutions"][0]["option_ids"], json!(["none"]));
    assert_eq!(fixture.settings(), Some(written));
    assert_eq!(fixture.read("QSET-0001").await?["done"], true);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_with_all_recommended_leaves_the_login_question_open() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    let bulk = with(
        with(pick("reply-1", "none"), "option_ids", json!({})),
        "all_recommended",
        json!(true),
    );
    let answer = fixture
        .result(ANSWER, with(bulk, "key", json!("QSET-0001")))
        .await?;
    assert_eq!(answer["resolutions"], json!([]));
    assert_eq!(fixture.settings().as_deref(), Some(USER));
    assert_eq!(fixture.set_lines()?, 1);
    assert_eq!(fixture.read("QSET-0001").await?["done"], false);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_answer_moves_its_set_from_the_waiting_list_to_the_sealed_one() -> TestResult {
    let fixture = Fixture::new(Some(USER))?;
    fixture.open("open-1", |_| {}).await?;
    assert_eq!(
        fixture.read("ACT-0001").await?,
        fixture.read("QSET-0001").await?
    );
    let keys = async |status: &str| -> Result<Value, Box<dyn Error>> {
        let list = fixture
            .result("question.read", json!({"status": status}))
            .await?;
        assert_eq!(list["legacy"], json!([]));
        Ok(list["sets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|opened| opened["set"]["key"].clone())
            .collect())
    };
    assert_eq!(keys("waiting").await?, json!(["QSET-0001"]));
    assert_eq!(keys("sealed").await?, json!([]));
    fixture.result(ANSWER, pick("reply-1", "none")).await?;
    assert_eq!(keys("waiting").await?, json!([]));
    assert_eq!(keys("sealed").await?, json!(["QSET-0001"]));
    Ok(())
}
