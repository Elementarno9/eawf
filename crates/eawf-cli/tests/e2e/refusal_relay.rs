//! Hub refusals as the built `eawf` prints them against a real test hub:
//! a lifecycle guard refusal keeps the hub's code, guard, message and
//! exit, and a torn last line of the Decision file stops `eawf status`
//! with the exit the exit table gives a file failing its schema.
#![cfg(unix)]

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_layout::process::command;
use eawf_layout::{Class, Repo};
use eawf_model::error::ErrorCode;
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The hub's registry file in its home.
const REGISTRY_FILE: &str = "registry.json";

/// The principal every write of these tests names.
const ACTOR: &str = "operator:OP-0001";

/// A git repository at `parent/<code>` managed as project `code`: an
/// empty Decision file and the repository configuration, nothing
/// committed.
fn managed(parent: &Path, code: &str) -> TestResult<Repo> {
    let root = parent.join(code.to_lowercase());
    fs::create_dir(&root)?;
    let root = fs::canonicalize(root)?;
    let status = command("git")
        .args(["init", "--quiet"])
        .current_dir(&root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(format!("git init exited {status}").into());
    }
    let repo = Repo {
        main_root: root,
        class: Class::Managed,
    };
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
    )?;
    Ok(repo)
}

/// Writes the registry of `home` holding `repo` under `code`, so the hub
/// first reads the repository on the first request for it.
fn register(home: &TestHome, repo: &Repo, code: &str) -> TestResult {
    let common_dir = repo.main_root.join(".git");
    let entry = RepoEntry {
        code: code.parse()?,
        repo_id: repo_id(&common_dir)?,
        main_root: repo.main_root.clone(),
        common_dir: Some(common_dir),
        workspace: None,
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    };
    Registry {
        repos: [(code.to_owned(), entry)].into(),
        ..Registry::default()
    }
    .write(&home.roots().hub_home.join(REGISTRY_FILE))?;
    Ok(())
}

/// Runs the built `eawf` in `cwd` against the hub home `home`.
fn eawf(home: &Path, cwd: &Path, args: &[&str]) -> TestResult<Output> {
    Ok(command(env!("CARGO_BIN_EXE_eawf"))
        .args(args)
        .current_dir(cwd)
        .env("EAWF_HOME", home)
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null())
        .output()?)
}

fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Runs `eawf <args>` and checks it exits 0.
fn eawf_ok(home: &Path, cwd: &Path, args: &[&str]) -> TestResult {
    let output = eawf(home, cwd, args)?;
    if output.status.code() == Some(0) {
        Ok(())
    } else {
        Err(format!("eawf {}: {}", args.join(" "), describe(&output)).into())
    }
}

fn document(output: &Output) -> TestResult<Value> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("stdout is not JSON ({error}): {}", describe(output)).into())
}

/// The exit status the hub's first refusal code gives `operation`.
fn exit_of(errors: &Value, operation: &str) -> TestResult<u8> {
    let code: ErrorCode = serde_json::from_value(errors[0]["code"].clone())?;
    code.exit_for_operation(operation)
        .map(|exit| exit.code())
        .ok_or_else(|| format!("{code:?} has no exit for {operation}").into())
}

#[test]
fn guard_refusal_relays_the_hubs_code_guard_message_and_exit_unchanged() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let repo = managed(dir.path(), "ABC")?;
    register(&home, &repo, "ABC")?;
    let hub = home.spawn()?;
    let home = hub.home().path();
    let root = &repo.main_root;
    eawf_ok(
        home,
        root,
        &[
            "task", "create", "ABC-0001", "--title", "Ship", "--intent", "Ship it.", "--actor",
            ACTOR,
        ],
    )?;

    // Only the hub's plan apply defers a draft Task, so the guard of that
    // edge refuses; the refusal writes nothing, so each ask meets the same
    // one.
    let edit = ["task", "edit", "ABC-0001", "--to", "DEFERRED"];
    let mut json_edit = vec!["--json"];
    json_edit.extend(edit);
    let relayed = eawf(home, root, &json_edit)?;
    let text = eawf(home, root, &edit)?;

    let mut client = hub.client()?;
    let shown = client.call(
        "entity.show",
        &json!({"cwd": root, "group": "task", "key": "ABC-0001"}),
    )?;
    let revision = shown["result"]["record"]["revision"]
        .as_u64()
        .ok_or_else(|| format!("entity.show: {shown}"))?;
    let direct = client.call(
        "domain.transition.apply",
        &json!({
            "cwd": root,
            "entity": {"kind": "task", "key": "ABC-0001"},
            "to": "DEFERRED",
            "reason": null,
            "expected_revision": revision,
            "idempotency_key": "direct-defer",
        }),
    )?;

    // The hub refuses with a domain refusal in its result, not a JSON-RPC
    // error, naming the guard.
    assert!(direct.get("error").is_none(), "{direct}");
    let answer = &direct["result"];
    assert_eq!(answer["status"], "refused", "{direct}");
    let errors = &answer["errors"];
    assert_eq!(errors.as_array().map(Vec::len), Some(1), "{direct}");
    assert_eq!(errors[0]["code"], "transition_guard_failed");
    assert_eq!(errors[0]["guard"], "plan_apply");
    let exit = exit_of(errors, "domain.transition.apply")?;
    assert_eq!(exit, 3);

    // `--json` prints the hub's refusals as they came and exits with
    // their status.
    assert_eq!(
        relayed.status.code(),
        Some(i32::from(exit)),
        "{}",
        describe(&relayed)
    );
    let envelope = document(&relayed)?;
    assert_eq!(&envelope["errors"], errors, "{}", describe(&relayed));
    assert_eq!(envelope["exit_code"], exit);
    assert!(envelope["correlation_id"].is_string(), "the hub answered");
    assert_eq!(String::from_utf8_lossy(&relayed.stderr), "");

    // Text mode prints the hub's message and the same exit.
    let message = errors[0]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("ABC-0001: "), "{message}");
    assert_eq!(text.status.code(), Some(i32::from(exit)));
    assert_eq!(
        String::from_utf8_lossy(&text.stderr),
        format!("error: {message}\nexit_code: 3 (STATE_CONFLICT)\n")
    );
    assert!(text.stdout.is_empty());
    Ok(())
}

/// Appends the first part of a Decision row to the Decision file of
/// `repo`, with no line end: a write cut short.
fn tear_decisions(repo: &Repo) -> TestResult<PathBuf> {
    let path = repo.decisions();
    let mut file = OpenOptions::new().append(true).open(&path)?;
    file.write_all(br#"{"key": "D1", "at": "2026-01-01T00:00:00Z", "title": "Keep"#)?;
    file.sync_all()?;
    Ok(path)
}

#[test]
fn status_on_a_torn_decision_line_exits_2_naming_the_file_and_line() -> TestResult {
    let home = TestHome::new()?;
    let dir = TempDir::new()?;
    let repo = managed(dir.path(), "ABC")?;
    let decisions = tear_decisions(&repo)?;
    register(&home, &repo, "ABC")?;
    let hub = home.spawn()?;
    let home = hub.home().path();
    let root = &repo.main_root;

    let json = eawf(home, root, &["--json", "status"])?;
    let text = eawf(home, root, &["status"])?;

    // The exit table's 2 is a file failing its closed schema.
    assert_eq!(json.status.code(), Some(2), "{}", describe(&json));
    let envelope = document(&json)?;
    let errors = &envelope["errors"];
    assert_eq!(errors.as_array().map(Vec::len), Some(1), "{envelope}");
    assert_eq!(errors[0]["code"], "schema_validation_failed");
    assert_eq!(exit_of(errors, "daemon.status")?, 2);
    assert_eq!(envelope["exit_code"], 2);
    let message = errors[0]["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with(&format!("{} line 1: ", decisions.display())),
        "{message}"
    );

    assert_eq!(text.status.code(), Some(2), "{}", describe(&text));
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert!(
        stderr.starts_with(&format!("error: {message}\n")),
        "{stderr}"
    );
    assert!(
        stderr.ends_with("exit_code: 2 (VALIDATION_ERROR)\n"),
        "{stderr}"
    );
    assert!(text.stdout.is_empty());
    Ok(())
}
