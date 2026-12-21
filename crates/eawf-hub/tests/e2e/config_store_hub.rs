//! `config.propose` on the user file, and `hub.drain` and
//! `daemon.shutdown` ending a real `eawfd`, in a temporary home whose
//! `EAWF_HOME` places the user file.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_hub::registry::REGISTRY_FILE;
use eawf_layout::{Class, Endpoint, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::hub_control::{ConfigProposeAnswer, ProposeOutcome};
use eawf_model::keys::TaskKey;
use eawf_model::status::{Lifecycle as _, TaskStatus};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::{Client, TestHome};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// The user file of the guarded tests: `approvals.accept` at its
/// strictest, under a comment.
const USER_FILE: &str = "\
schema_version = \"2.0\"

# Acceptance always asks on this machine.
[approvals]
accept = \"ask\"
fix_loop.max_rounds = 3
";

/// How long the hub may take to exit once its drain has answered.
const EXIT_WAIT: Duration = Duration::from_secs(2);

/// How long a hub may take to answer ping ready.
const READY_WAIT: Duration = Duration::from_secs(10);

fn user_file(home: &TestHome) -> PathBuf {
    home.roots().config.join("config.toml")
}

fn socket(home: &TestHome) -> Result<&Path, Box<dyn Error>> {
    match &home.roots().endpoint {
        Endpoint::Socket(path) => Ok(path),
        Endpoint::Pipe(_) => Err("a test home has a socket".into()),
    }
}

fn propose(client: &mut Client, params: &Value) -> Result<ConfigProposeAnswer, Box<dyn Error>> {
    let reply = client.call("config.propose", params)?;
    Ok(serde_json::from_value(reply["result"].clone())?)
}

#[test]
fn config_propose_holds_a_guarded_loosening_in_the_user_file() -> TestResult {
    let home = TestHome::new()?;
    let path = user_file(&home);
    fs::create_dir_all(home.roots().config.as_path())?;
    fs::write(&path, USER_FILE)?;
    let cwd = home.path().to_path_buf();
    let hub = home.spawn()?;
    let mut client = hub.client()?;

    let held = propose(
        &mut client,
        &json!({
            "idempotency_key": "k-loosen",
            "cwd": cwd,
            "key": "approvals.accept",
            "op": "set",
            "value": "\"auto_when_green\"",
            "layer": "user",
        }),
    )?;

    assert_eq!(held.outcome, ProposeOutcome::HeldForQuestion, "{held:?}");
    assert_eq!(held.question, None);
    let code = held.errors.first().map(|error| error.code);
    assert_eq!(code, Some(ErrorCode::GuardedLooseningHeld));
    assert_eq!(
        ErrorCode::GuardedLooseningHeld.exit(),
        Some(ExitCode::NeedsOperator)
    );
    assert!(
        held.diff.contains("+accept = \"auto_when_green\""),
        "{}",
        held.diff
    );
    assert_eq!(
        fs::read(&path)?,
        USER_FILE.as_bytes(),
        "the file is untouched"
    );
    Ok(())
}

#[test]
fn config_propose_applies_a_guarded_tightening_in_the_user_file() -> TestResult {
    let home = TestHome::new()?;
    let path = user_file(&home);
    fs::create_dir_all(home.roots().config.as_path())?;
    fs::write(&path, USER_FILE)?;
    let cwd = home.path().to_path_buf();
    let hub = home.spawn()?;
    let mut client = hub.client()?;

    let applied = propose(
        &mut client,
        &json!({
            "idempotency_key": "k-tighten",
            "cwd": cwd,
            "key": "approvals.fix_loop.max_rounds",
            "op": "set",
            "value": "1",
        }),
    )?;

    assert_eq!(applied.outcome, ProposeOutcome::Applied, "{applied:?}");
    let written = fs::read_to_string(&path)?;
    assert!(written.contains("# Acceptance always asks on this machine.\n"));
    assert!(written.contains("fix_loop.max_rounds = 1"), "{written}");
    assert!(written.contains("accept = \"ask\""), "{written}");
    Ok(())
}

/// A managed repository of project `HUB` with a format-2 store, and the
/// registry of `home` holding it.
fn registered_store(home: &TestHome, parent: &Path) -> Result<Repo, Box<dyn Error>> {
    let main = parent.join("main");
    fs::create_dir_all(&main)?;
    let status = Command::new("git")
        .arg("-C")
        .arg(&main)
        .args(["init", "--quiet", "--initial-branch=main"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err("git init failed".into());
    }
    let main = fs::canonicalize(main)?;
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
        "schema_version = \"2.0\"\n\n[project]\ncode = \"HUB\"\n",
    )?;
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse(home.instance())?,
    };
    Log::open(&repo, "HUB".parse()?, writer, |_| {})?.append(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: "HUB-0001".parse::<TaskKey>()?,
            status: TaskStatus::ALL[0],
            request: None,
        }),
    })?;
    let common_dir = main.join(".git");
    let entry = RepoEntry {
        code: "HUB".parse()?,
        repo_id: repo_id(&common_dir)?,
        main_root: main,
        common_dir: Some(common_dir),
        workspace: None,
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    };
    Registry {
        repos: [("HUB".to_owned(), entry)].into_iter().collect(),
        ..Registry::default()
    }
    .write(&home.roots().hub_home.join(REGISTRY_FILE))?;
    Ok(repo)
}

/// Starts `eawfd` in `home` and waits until it answers ready.
fn start(home: &TestHome) -> Result<Child, Box<dyn Error>> {
    let mut child = home.eawfd().spawn()?;
    let deadline = Instant::now() + READY_WAIT;
    while Instant::now() < deadline {
        if let Ok(mut client) = Client::connect(socket(home)?)
            && let Ok(reply) = client.call("daemon.ping", &json!({}))
            && reply["result"]["state"] == "ready"
        {
            return Ok(child);
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("eawfd did not answer ready".into())
}

/// Waits up to [`EXIT_WAIT`] for `child` to exit and returns whether it
/// exited 0; kills it when it does not exit in time.
fn exits_in_time(child: &mut Child) -> Result<bool, Box<dyn Error>> {
    let deadline = Instant::now() + EXIT_WAIT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(false)
}

/// Every file of `dir` with its bytes.
fn files(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        files.insert(path.clone(), fs::read(&path)?);
    }
    Ok(files)
}

/// Loads the repository in the hub, sends `method`, and checks the hub
/// exits in time with the store's lock released and no line added.
fn ends_the_hub(method: &str, params: &Value) -> Result<Value, Box<dyn Error>> {
    let home = TestHome::new()?;
    let scratch = tempfile::tempdir()?;
    let repo = registered_store(&home, scratch.path())?;
    let log_dir = repo.runtime(RuntimeKind::Log)?;
    let before = files(&log_dir)?;
    let mut child = start(&home)?;
    let mut client = Client::connect(socket(&home)?)?;
    let loaded = client.call(
        "store.upgrade",
        &json!({ "idempotency_key": "k-load", "code": "HUB" }),
    )?;
    assert_eq!(loaded["result"]["to_format"], 2, "{loaded}");

    let reply = client.call(method, params)?;

    let exited = exits_in_time(&mut child)?;
    assert!(exited, "eawfd did not exit 0 within {EXIT_WAIT:?}");
    assert_eq!(files(&log_dir)?, before, "no line added");
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse(home.instance())?,
    };
    drop(Log::open(&repo, "HUB".parse()?, writer, |_| {})?);
    Ok(reply)
}

#[test]
fn store_upgrade_and_drain_drain_stops_every_writer_and_exits_within_two_seconds() -> TestResult {
    let reply = ends_the_hub("hub.drain", &json!({}))?;

    assert_eq!(reply["result"]["live_runs"], 0, "{reply}");
    assert!(reply["result"]["drained_at"].is_string(), "{reply}");
    Ok(())
}

#[test]
fn store_upgrade_and_drain_shutdown_stops_every_writer_and_exits() -> TestResult {
    let reply = ends_the_hub(
        "daemon.shutdown",
        &json!({ "idempotency_key": "k-shutdown" }),
    )?;

    assert_eq!(reply["result"]["drained"], true, "{reply}");
    assert!(reply["result"]["shutdown_at"].is_string(), "{reply}");
    Ok(())
}

#[test]
fn store_upgrade_and_drain_shutdown_refuses_an_unknown_field_and_keeps_serving() -> TestResult {
    let hub = TestHome::new()?.spawn()?;
    let mut client = hub.client()?;

    let reply = client.call(
        "daemon.shutdown",
        &json!({ "idempotency_key": "k-long", "timeout_seconds": 30 }),
    )?;

    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    let ping = client.call("daemon.ping", &json!({}))?;
    assert_eq!(ping["result"]["state"], "ready", "the hub still serves");
    Ok(())
}
