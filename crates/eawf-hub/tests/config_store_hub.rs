//! `config.propose` on the repository file and the catalogue, and
//! `store.upgrade` on a format-2 store, served by an in-process hub. The
//! user file and the hub's exit are proven against a spawned `eawfd` in
//! `tests/e2e/config_store_hub.rs`.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use eawf_hub::ops::store::outcome;
use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::hub_control::StoreUpgradeAnswer;
use eawf_model::hub_control::{ConfigProposeAnswer, ProposeOutcome};
use eawf_model::keys::TaskKey;
use eawf_model::status::{Lifecycle as _, TaskStatus};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The repository file of the fixture: a comment line above the key the
/// tests set, and one above its table.
const REPOSITORY_FILE: &str = "\
schema_version = \"2.0\"

[project]
code = \"CFG\"

# Batches run in the hub unless a session drives them.
[dispatch]
# The driver of every Batch.
driver = \"hub\"   # the default
";

fn git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("git {} failed", args.join(" ")).into())
    }
}

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test-config")?,
    })
}

/// A hub home and one registered managed repository of project `CFG`.
struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    repo: Repo,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        let home = root.join("home");
        let main = root.join("main");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&main)?;
        git(&main, &["init", "--quiet", "--initial-branch=main"])?;
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(repo.config(), REPOSITORY_FILE)?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "CFG".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main,
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        Registry {
            repos: [("CFG".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        Ok(Self {
            _dir: dir,
            home,
            repo,
        })
    }

    /// A hub of this home; must be built on a Tokio runtime.
    fn hub(&self) -> Result<Arc<Hub>, Box<dyn Error>> {
        let writer = writer_info()?;
        Ok(Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(Settings::new(writer.clone())),
            registry: RegistryTask::load(Identity::running(writer.instance, self.home.clone())),
            started_at: std::time::SystemTime::now(),
        }))
    }

    /// Writes one record, so the store holds a format-2 segment header
    /// in its `state` stream, and releases the store's lock.
    fn format_two_store(&self) -> TestResult {
        let mut log = Log::open(&self.repo, "CFG".parse()?, writer_info()?, |_| {})?;
        log.append(NewRecord {
            actor: "operator:OP-0001".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: "CFG-0001".parse::<TaskKey>()?,
                status: TaskStatus::ALL[0],
                request: None,
            }),
        })?;
        Ok(())
    }

    /// Every file of the store's log folder with its bytes.
    fn segments(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(self.repo.runtime(RuntimeKind::Log)?)? {
            let path = entry?.path();
            files.insert(path.clone(), fs::read(&path)?);
        }
        Ok(files)
    }
}

/// Sends one request and returns its `result`.
async fn call(hub: &Arc<Hub>, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
    let frame = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let line = answer(hub, frame.to_string().as_bytes())
        .await
        .ok_or("no answer")?;
    let mut reply: Value = serde_json::from_str(&line)?;
    match reply.get_mut("result") {
        Some(result) => Ok(result.take()),
        None => Err(format!("{method} failed: {line}").into()),
    }
}

async fn propose(hub: &Arc<Hub>, params: Value) -> Result<ConfigProposeAnswer, Box<dyn Error>> {
    Ok(serde_json::from_value(
        call(hub, "config.propose", params).await?,
    )?)
}

/// The code of the first error of a refused or held answer.
fn first_code(answer: &ConfigProposeAnswer) -> Option<ErrorCode> {
    answer.errors.first().map(|error| error.code)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_refuses_an_unknown_key_naming_the_nearest_catalogue_key() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;

    let refused = propose(
        &hub,
        json!({
            "idempotency_key": "k-unknown",
            "cwd": fixture.repo.main_root,
            "key": "approvals.acept",
            "op": "set",
            "value": "\"ask\"",
        }),
    )
    .await?;

    assert_eq!(refused.outcome, ProposeOutcome::Refused);
    assert_eq!(
        first_code(&refused),
        Some(ErrorCode::SchemaValidationFailed)
    );
    assert_eq!(
        ErrorCode::SchemaValidationFailed.exit(),
        Some(ExitCode::ValidationError)
    );
    assert!(
        refused.errors[0]
            .message
            .contains("nearest valid key: approvals.accept"),
        "{:?}",
        refused.errors
    );
    assert_eq!(fs::read_to_string(fixture.repo.config())?, REPOSITORY_FILE);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_set_in_the_repository_file_keeps_the_comment_above_the_key() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;

    let applied = propose(
        &hub,
        json!({
            "idempotency_key": "k-driver",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
            "value": "\"session\"",
        }),
    )
    .await?;

    assert_eq!(applied.outcome, ProposeOutcome::Applied, "{applied:?}");
    assert_eq!(applied.proposal_id, "k-driver");
    assert_eq!(applied.file, Repo::CONFIG_REL);
    assert!(
        applied.diff.contains("-driver = \"hub\""),
        "{}",
        applied.diff
    );
    assert!(
        applied.diff.contains("+driver = \"session\""),
        "{}",
        applied.diff
    );
    let written = fs::read_to_string(fixture.repo.config())?;
    let before: Vec<&str> = REPOSITORY_FILE.lines().collect();
    let after: Vec<&str> = written.lines().collect();
    assert_eq!(after.len(), before.len(), "{written}");
    let changed: Vec<usize> = (0..before.len())
        .filter(|line| before[*line] != after[*line])
        .collect();
    assert_eq!(changed.len(), 1, "{written}");
    assert!(
        after[changed[0]].starts_with("driver = \"session\""),
        "{written}"
    );
    assert_eq!(after[changed[0] - 1], "# The driver of every Batch.");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_dry_run_answers_the_diff_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;

    let dry = propose(
        &hub,
        json!({
            "idempotency_key": "k-dry",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
            "value": "\"session\"",
            "dry_run": true,
        }),
    )
    .await?;

    assert_eq!(dry.outcome, ProposeOutcome::Applied);
    assert!(dry.diff.contains("+driver = \"session\""), "{}", dry.diff);
    assert_eq!(fs::read_to_string(fixture.repo.config())?, REPOSITORY_FILE);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_refuses_a_value_outside_the_key_scope_or_type() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let local = fixture.repo.main_root.join(Repo::LOCAL_CONFIG_REL);

    let out_of_layer = propose(
        &hub,
        json!({
            "idempotency_key": "k-layer",
            "cwd": fixture.repo.main_root,
            "key": "local.scratch_root",
            "op": "set",
            "value": "\"scratch\"",
            "layer": "local",
        }),
    )
    .await?;
    let wrong_value = propose(
        &hub,
        json!({
            "idempotency_key": "k-type",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
            "value": "\"nowhere\"",
        }),
    )
    .await?;
    let not_a_literal = propose(
        &hub,
        json!({
            "idempotency_key": "k-literal",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
            "value": "session",
        }),
    )
    .await?;
    let missing_value = propose(
        &hub,
        json!({
            "idempotency_key": "k-missing",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
        }),
    )
    .await?;

    assert_eq!(
        first_code(&out_of_layer),
        Some(ErrorCode::ConfigLayerRefused)
    );
    assert_eq!(
        ErrorCode::ConfigLayerRefused.exit(),
        Some(ExitCode::ValidationError)
    );
    for refused in [&out_of_layer, &wrong_value, &not_a_literal, &missing_value] {
        assert_eq!(refused.outcome, ProposeOutcome::Refused, "{refused:?}");
    }
    for refused in [&wrong_value, &not_a_literal, &missing_value] {
        assert_eq!(first_code(refused), Some(ErrorCode::SchemaValidationFailed));
    }
    assert!(!local.exists());
    assert_eq!(fs::read_to_string(fixture.repo.config())?, REPOSITORY_FILE);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_unset_removes_the_key_and_refuses_a_key_not_set() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;

    let unset = propose(
        &hub,
        json!({
            "idempotency_key": "k-unset",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "unset",
        }),
    )
    .await?;
    let again = propose(
        &hub,
        json!({
            "idempotency_key": "k-unset-again",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "unset",
        }),
    )
    .await?;

    assert_eq!(unset.outcome, ProposeOutcome::Applied, "{unset:?}");
    let written = fs::read_to_string(fixture.repo.config())?;
    assert!(!written.contains("driver ="), "{written}");
    assert!(written.contains("code = \"CFG\""), "{written}");
    assert_eq!(again.outcome, ProposeOutcome::Refused);
    assert_eq!(first_code(&again), Some(ErrorCode::UsageError));
    assert_eq!(fs::read_to_string(fixture.repo.config())?, written);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_upgrade_and_drain_upgrade_answers_nothing_to_upgrade_at_format_two() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.format_two_store()?;
    let before = fixture.segments()?;
    assert!(!before.is_empty());
    let hub = fixture.hub()?;

    let upgraded: StoreUpgradeAnswer = serde_json::from_value(
        call(
            &hub,
            "store.upgrade",
            json!({ "idempotency_key": "k-upgrade", "code": "CFG" }),
        )
        .await?,
    )?;

    assert_eq!(upgraded.code.as_str(), "CFG");
    assert_eq!((upgraded.from_format, upgraded.to_format), (2, 2));
    assert!(upgraded.question.is_none() && upgraded.segment.is_none());
    assert_eq!(
        outcome(&upgraded).to_string(),
        "CFG is at format 2; nothing to upgrade"
    );
    assert_eq!(fixture.segments()?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_upgrade_and_drain_upgrade_refuses_an_unregistered_code() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;

    let refused = call(
        &hub,
        "store.upgrade",
        json!({ "idempotency_key": "k-nope", "code": "NOPE" }),
    )
    .await?;

    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["errors"][0]["code"], "repo_not_registered");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_upgrade_and_drain_drain_commits_every_queued_record_and_releases_the_lock()
-> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let state = hub.repos.open(&"CFG".parse()?, &fixture.repo).await?;
    let mut queued = Vec::new();
    for number in 1..=50 {
        queued.push(state.submit(NewRecord {
            actor: "operator:OP-0001".to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: format!("CFG-{number:04}").parse::<TaskKey>()?,
                status: TaskStatus::ALL[0],
                request: None,
            }),
        })?);
    }
    drop(state);

    let drained = call(&hub, "hub.drain", json!({ "now": true })).await?;

    assert_eq!(drained["live_runs"], 0, "{drained}");
    assert!(drained["drained_at"].is_string(), "{drained}");
    for acknowledgement in queued {
        acknowledgement.await?;
    }
    let mut lines = 0;
    drop(Log::open(
        &fixture.repo,
        "CFG".parse()?,
        writer_info()?,
        |_| lines += 1,
    )?);
    assert_eq!(lines, 51, "one header and every queued record");
    let after = propose(
        &hub,
        json!({
            "idempotency_key": "k-after",
            "cwd": fixture.repo.main_root,
            "key": "dispatch.driver",
            "op": "set",
            "value": "\"session\"",
        }),
    )
    .await?;
    assert_eq!(first_code(&after), Some(ErrorCode::HubUnreachable));
    assert_eq!(fs::read_to_string(fixture.repo.config())?, REPOSITORY_FILE);
    Ok(())
}

fn profiles(op: &str, key: &str, cwd: &Path, value: &str) -> Value {
    json!({
        "idempotency_key": key,
        "cwd": cwd,
        "key": "rules.profiles",
        "op": op,
        "value": value,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_replays_a_retried_add_once_across_a_restart() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.repo.main_root.clone();
    let hub = fixture.hub()?;

    let first = propose(&hub, profiles("add", "k-add", &cwd, "\"python\"")).await?;
    let removed = propose(&hub, profiles("remove", "k-remove", &cwd, "\"python\"")).await?;
    let retried = propose(&hub, profiles("add", "k-add", &cwd, "\"python\"")).await?;

    assert_eq!(first.outcome, ProposeOutcome::Applied, "{first:?}");
    assert!(!first.replayed);
    assert_eq!(removed.outcome, ProposeOutcome::Applied, "{removed:?}");
    assert!(retried.replayed, "{retried:?}");
    assert_eq!(retried.diff, first.diff);
    let written = fs::read_to_string(fixture.repo.config())?;
    assert!(
        !written.contains("python"),
        "the retry applied again: {written}"
    );

    // A drain stops the writer as an exit does, so the next hub can
    // take the store.
    hub.repos.drain().await;
    drop(hub);
    let restarted = fixture.hub()?;
    let after_restart = propose(&restarted, profiles("add", "k-add", &cwd, "\"python\"")).await?;
    assert!(after_restart.replayed, "{after_restart:?}");
    assert_eq!(fs::read_to_string(fixture.repo.config())?, written);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_refuses_a_key_reused_for_another_request() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.repo.main_root.clone();
    let hub = fixture.hub()?;

    propose(&hub, profiles("add", "k-once", &cwd, "\"python\"")).await?;
    let written = fs::read_to_string(fixture.repo.config())?;
    let reused = propose(&hub, profiles("add", "k-once", &cwd, "\"plotting\"")).await?;

    assert_eq!(reused.outcome, ProposeOutcome::Refused, "{reused:?}");
    assert_eq!(first_code(&reused), Some(ErrorCode::IdempotencyConflict));
    assert_eq!(
        ErrorCode::IdempotencyConflict.exit(),
        Some(ExitCode::StateConflict)
    );
    assert_eq!(fs::read_to_string(fixture.repo.config())?, written);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_waits_for_another_holder_of_the_config_lock() -> TestResult {
    let fixture = Fixture::new()?;
    let hub = fixture.hub()?;
    let lock_path = fixture
        .repo
        .main_root
        .join(Repo::LOCAL_DIR_REL)
        .join("config.lock");
    fs::create_dir_all(fixture.repo.main_root.join(Repo::LOCAL_DIR_REL))?;
    let held = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    held.lock()?;

    let pending = tokio::spawn({
        let hub = Arc::clone(&hub);
        let cwd = fixture.repo.main_root.clone();
        async move {
            propose(
                &hub,
                json!({
                    "idempotency_key": "k-locked",
                    "cwd": cwd,
                    "key": "dispatch.driver",
                    "op": "set",
                    "value": "\"session\"",
                }),
            )
            .await
            .map_err(|error| error.to_string())
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    assert!(
        !pending.is_finished(),
        "the proposal did not wait for the lock"
    );
    assert_eq!(fs::read_to_string(fixture.repo.config())?, REPOSITORY_FILE);
    drop(held);
    let applied = pending.await??;
    assert_eq!(applied.outcome, ProposeOutcome::Applied, "{applied:?}");
    assert!(fs::read_to_string(fixture.repo.config())?.contains("driver = \"session\""));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_propose_keeps_receipts_readable_after_a_torn_append() -> TestResult {
    let fixture = Fixture::new()?;
    let cwd = fixture.repo.main_root.clone();
    fs::write(
        fixture.home.join("config-proposals.jsonl"),
        "{\"stamp\":{\"operation\":\"config.pro",
    )?;
    let hub = fixture.hub()?;

    let python = propose(&hub, profiles("add", "k-python", &cwd, "\"python\"")).await?;
    let plotting = propose(&hub, profiles("add", "k-plotting", &cwd, "\"plotting\"")).await?;
    let python_again = propose(&hub, profiles("add", "k-python", &cwd, "\"python\"")).await?;
    let plotting_again = propose(&hub, profiles("add", "k-plotting", &cwd, "\"plotting\"")).await?;

    for applied in [&python, &plotting] {
        assert_eq!(applied.outcome, ProposeOutcome::Applied, "{applied:?}");
        assert!(!applied.replayed);
    }
    for replayed in [&python_again, &plotting_again] {
        assert!(replayed.replayed, "{replayed:?}");
    }
    let written = fs::read_to_string(fixture.repo.config())?;
    assert!(
        written.contains("python") && written.contains("plotting"),
        "{written}"
    );
    Ok(())
}
