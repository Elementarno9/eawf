//! `eawf hub install` on Windows as a standard user: it writes the
//! autostart value of a test instance under the current user's `Run` key,
//! naming the `eawfd.exe` of the install record's `bin_dir`, and starts
//! the hub. The test writes the real key and removes it again.
#![cfg(windows)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;

use eawf_platform::supervisor::{RUN_KEY, read_run_value, remove_run_value};
use eawf_testkit::TestHome;
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

/// Ends the hub the install started, by the pid of its `hub.json`.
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
fn hub_install_windows_writes_the_autostart_value_naming_the_records_bin_dir() -> TestResult {
    let home = TestHome::new()?;
    let name = format!("eawf-hub-{}", home.instance());

    let mut command = eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"));
    let output = home
        .select(&mut command)
        .args(["hub", "install"])
        .stdin(Stdio::null())
        .output()?;
    let value = read_run_value(RUN_KEY, &name);
    stop_hub(&home);
    remove_run_value(RUN_KEY, &name)?;

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record: Value =
        serde_json::from_slice(&fs::read(home.roots().hub_home.join("instance.json"))?)?;
    let bin_dir = PathBuf::from(record["bin_dir"].as_str().ok_or("no bin_dir")?);
    let value = value?.ok_or("no autostart value")?;
    assert_eq!(value.binary(), Some(bin_dir.join("eawfd.exe")));
    assert!(
        value
            .data
            .ends_with(&format!("--instance {} --background", home.instance())),
        "{}",
        value.data
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        stdout.contains(&format!("hub {} ready (pid ", home.instance())),
        "{stdout}"
    );
    Ok(())
}
