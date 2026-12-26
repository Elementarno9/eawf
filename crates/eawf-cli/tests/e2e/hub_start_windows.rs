//! The Windows start path: without the autostart value no verb starts a
//! hub and `eawf status` exits 4 with `hub_unsupervised`; with the value,
//! the hub that `eawf hub install` starts outlives the `eawf` process that
//! started it. The second test writes the current user's `Run` key and
//! removes it again.
#![cfg(windows)]

use std::error::Error;
use std::fs;
use std::process::{Output, Stdio};

use eawf_layout::Endpoint;
use eawf_platform::supervisor::{RUN_KEY, read_run_value, remove_run_value};
use eawf_testkit::TestHome;
use serde_json::Value;

use crate::hub_install_windows::{hub_log, output_once_exited};
use crate::pipe_windows::{Fixture, describe, document, pipe_exists, test_instance};

type TestResult = Result<(), Box<dyn Error>>;

fn eawf(home: &TestHome, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    let mut command = eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"));
    output_once_exited(home.select(&mut command).args(args).stdin(Stdio::null()))
}

/// Whether the hub of `home` runs: its named pipe exists. A Windows hub
/// takes no lock on its `hub.json`; the pipe is its single-instance claim.
fn hub_runs(home: &TestHome) -> Result<bool, Box<dyn Error>> {
    match &home.roots().endpoint {
        Endpoint::Pipe(pipe) => Ok(pipe_exists(
            &pipe.name(&eawf_platform::sid::current_user_sid()?),
        )),
        Endpoint::Socket(path) => Err(format!("a socket endpoint: {}", path.display()).into()),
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
fn hub_start_windows_with_the_autostart_value_the_hub_outlives_its_starter() -> TestResult {
    let home = TestHome::new()?;
    let name = format!("eawf-hub-{}", home.instance());

    let output = eawf(&home, &["hub", "install"]);
    let outlives = hub_runs(&home);
    let log = hub_log(&home);
    stop_hub(&home);
    remove_run_value(RUN_KEY, &name)?;
    let output = output?;

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}\n{log}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        outlives?,
        "the hub ended with the eawf that started it\n{log}"
    );
    Ok(())
}
