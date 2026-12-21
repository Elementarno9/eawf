//! The Windows start path: without the autostart value no verb starts a
//! hub and `eawf status` exits 4 with `hub_unsupervised`; with the value,
//! the hub that `eawf hub install` starts outlives the `eawf` process that
//! started it. The second test writes the current user's `Run` key, so
//! both are ignored by default and the Windows gate leg runs them with
//! `--include-ignored`.
#![cfg(windows)]

use std::error::Error;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::process::{Output, Stdio};

use eawf_platform::supervisor::{RUN_KEY, read_run_value, remove_run_value};
use eawf_testkit::TestHome;
use serde_json::Value;

use crate::pipe_windows::{Fixture, describe, document, pipe_exists, test_instance};

type TestResult = Result<(), Box<dyn Error>>;

fn eawf(home: &TestHome, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    Ok(eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"))
        .args(args)
        .env("EAWF_HOME", home.path())
        .env_remove("EAWF_INSTANCE")
        .stdin(Stdio::null())
        .output()?)
}

/// Whether a hub holds the lock on the home's `hub.json`.
fn hub_runs(home: &TestHome) -> Result<bool, Box<dyn Error>> {
    let file = match File::open(&home.roots().hub_json) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Ends the hub of `home`, by the pid of its `hub.json`.
fn stop_hub(home: &TestHome) {
    let pid = fs::read(&home.roots().hub_json)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|record| record["pid"].as_u64());
    if let Some(pid) = pid {
        let _ = eawf_layout::process::command("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[test]
#[ignore = "the Windows gate leg runs the start path checks"]
fn hub_start_windows_without_the_autostart_value_starts_nothing_and_exits_4() -> TestResult {
    let fixture = Fixture::new()?;
    let instance = test_instance();
    let value = format!("eawf-hub-{instance}");
    assert!(
        read_run_value(RUN_KEY, &value)?.is_none(),
        "a fresh instance has an autostart value"
    );
    let repo = fixture.managed("ABC")?;

    let output = fixture.eawf(&repo, &instance, &["status", "--json"])?;

    assert_eq!(output.status.code(), Some(4), "{}", describe(&output));
    let refusal = &document(&output)?["errors"][0];
    assert_eq!(
        refusal["code"], "hub_unsupervised",
        "no pipe of the instance means no hub"
    );
    assert!(
        refusal["remediation"]
            .as_str()
            .is_some_and(|hint| hint.contains("eawf hub install")),
        "{refusal}"
    );
    let pipe = fixture.pipe_name(&instance)?;
    assert!(!pipe_exists(&pipe), "a hub started on {pipe}");
    assert!(
        !fixture.roots(&instance)?.hub_json.exists(),
        "a hub started and wrote its hub.json"
    );
    Ok(())
}

#[test]
#[ignore = "writes the current user's Run key and starts a hub; the Windows gate leg runs it"]
fn hub_start_windows_with_the_autostart_value_the_hub_outlives_its_starter() -> TestResult {
    let home = TestHome::new()?;
    let name = format!("eawf-hub-{}", home.instance());

    let output = eawf(&home, &["hub", "install"])?;
    let outlives = hub_runs(&home);
    stop_hub(&home);
    remove_run_value(RUN_KEY, &name)?;

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(outlives?, "the hub ended with the eawf that started it");
    Ok(())
}
