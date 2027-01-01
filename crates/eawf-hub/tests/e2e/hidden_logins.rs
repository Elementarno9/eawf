//! A hub of the testkit finds no login of the user who runs the tests, so it
//! can start no worker that they pay for.
//!
//! Every login here is made up, and the `codex` on the hub's `PATH` is a
//! script that exits at once.
#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use eawf_testkit::{TestHome, binary};
use serde_json::json;

use super::plan_to_closed::{POLL, Running, TestResult, WAIT, plan, repository, text};
use super::short_memory;

/// The variable that marks the process of the made-up user.
const CALLER: &str = "EAWF_TEST_CALLER";

/// The variable of an API key.
const KEY: &str = "OPENAI_API_KEY";

/// Runs the `eawf` of this build against the hub of `home` and returns what it
/// printed, with whether it exited 0.
fn eawf(home: &TestHome, dir: &Path, args: &[&str]) -> TestResult<(String, bool)> {
    let eawfd = binary::eawfd()?;
    let folder = eawfd.parent().ok_or("no parent")?;
    let mut command = eawf_layout::process::command(binary::sibling("eawf", folder)?);
    let command = home.select(&mut command).args(args).current_dir(dir);
    let output = command.stdin(Stdio::null()).output()?;
    Ok((text(&output), output.status.success()))
}

/// Starts `hub` and waits until the status or the list of Runs that `eawf`
/// prints in `dir` says one of `says`.
fn until(home: &TestHome, hub: &mut Command, dir: &Path, says: &[&str]) -> TestResult<Running> {
    let mut running = Running(hub.spawn()?);
    let deadline = Instant::now() + WAIT;
    loop {
        // It takes itself for a second hub and exits with 0 while a process of
        // the hub killed before it still has the lock.
        if let Some(status) = running.0.try_wait()? {
            if !status.success() {
                return Err(format!("the hub ended: {status}").into());
            }
            running = Running(hub.spawn()?);
        }
        let (mut told, _) = eawf(home, dir, &["status"])?;
        told.push_str(&eawf(home, dir, &["run", "list"])?.0);
        if says.iter().any(|one| told.contains(one)) {
            return Ok(running);
        }
        if Instant::now() > deadline {
            let queue = home
                .queue(dir)
                .map_or_else(|error| error.to_string(), |told| told.to_string());
            return Err(format!("none of {says:?} in {told}\nadmission: {queue}").into());
        }
        thread::sleep(POLL);
    }
}

/// Checks, as the made-up user with the home `caller`, that the hub starts no
/// worker on the login `auth`, and starts one once it is given that login.
fn finds_none(auth: &str, caller: &Path) -> TestResult {
    let folder = tempfile::tempdir()?;
    let repo = repository(folder.path())?;
    let main = &repo.main_root;
    let home = TestHome::new()?;
    let config = &home.roots().config;
    fs::create_dir_all(config)?;
    let route = r#"{ provider = "codex", model = "gpt-6.1-sol", effort = "high" }"#;
    fs::write(
        config.join("config.toml"),
        format!(
            "schema_version = \"2.0\"\n\n[operator]\nprincipal = \"OP-0001\"\n\n\
             [accounts.codex]\nauth = \"{auth}\"\n\n[routing.routes]\n\"implement@S\" = {route}\n"
        ),
    )?;
    let ok = |args: &[&str]| -> TestResult {
        let (told, is_ok) = eawf(&home, main, args)?;
        is_ok.then_some(()).ok_or_else(|| told.into())
    };

    let hub = until(
        &home,
        &mut home.eawfd(),
        main,
        &["is in no repository registered here"],
    )?;
    ok(&["repo", "add", "."])?;
    let operator = "operator:OP-0001";
    ok(&[
        "track", "create", "TRK-CORE", "--name", "Core", "--actor", operator,
    ])?;
    let request = json!({
        "cwd": ".",
        "idempotency_key": "submit-1",
        "proposal": plan(),
        "actor": "ABC-PLANNER",
    });
    let file = folder.path().join("plan.json");
    fs::write(&file, request.to_string())?;
    let file = file.to_str().ok_or("a path of another encoding")?;
    ok(&["plan", "submit", "--from-spec", file])?;
    ok(&["question", "reply", "ACT-0001", "--pick", "approve"])?;
    drop(hub);

    let missing = ["ABC-0001 waits for a worker: login_missing"];
    let hub = until(&home, &mut home.eawfd(), main, &missing)?;
    let (runs, _) = eawf(&home, main, &["run", "list"])?;
    assert!(!runs.contains("RUN-"), "{runs}");
    drop(hub);

    // The same hub finds the login when it is given one, so nothing else kept
    // it from starting the worker.
    let mut given = home.eawfd();
    given.env("HOME", caller).env(KEY, "made-up");
    let is_short = short_memory::is_short()?;
    let _hub = until(&home, &mut given, main, &[short_memory::FIRST])?;
    if is_short {
        short_memory::is_told(&home, main)?;
    }
    Ok(())
}

#[test]
fn hub_of_the_testkit_finds_no_login_of_its_caller() -> TestResult {
    if cfg!(target_os = "linux") && !Path::new("/usr/bin/bwrap").is_file() {
        // The hub looks for no login where it has no jail for a worker.
        return Ok(());
    }
    if std::env::var_os(CALLER).is_some() {
        let caller = std::env::home_dir().ok_or("no home")?;
        finds_none("subscription", &caller)?;
        return finds_none("api_key", &caller);
    }
    let folder = tempfile::tempdir()?;
    let caller = fs::canonicalize(folder.path())?;
    let store = caller.join(".codex");
    fs::create_dir_all(&store)?;
    fs::write(store.join("auth.json"), "{}")?;
    let bin = caller.join("bin");
    fs::create_dir_all(&bin)?;
    let codex = bin.join("codex");
    fs::write(&codex, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755))?;

    // Built here, as the made-up user has no toolchain.
    let eawfd = binary::eawfd()?;
    let built = eawfd.parent().ok_or("no parent")?;
    binary::sibling("eawf", built)?;
    let path = std::env::join_paths([bin.as_os_str(), OsStr::new("/usr/bin"), OsStr::new("/bin")])?;
    let name = "hidden_logins::hub_of_the_testkit_finds_no_login_of_its_caller";
    let output = eawf_layout::process::command(std::env::current_exe()?)
        .args([name, "--exact", "--nocapture"])
        .env(CALLER, "1")
        .env("EAWF_TEST_BIN_DIR", built)
        .env("PATH", path)
        .env("HOME", &caller)
        .env("CODEX_HOME", &store)
        .env("CLAUDE_CONFIG_DIR", caller.join(".claude"))
        .envs([KEY, "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"].map(|name| (name, "made-up")))
        .stdin(Stdio::null())
        .output()?;
    let told = text(&output);
    assert!(
        output.status.success() && told.contains("1 passed"),
        "{told}"
    );
    println!("{told}");
    Ok(())
}
