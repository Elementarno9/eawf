//! The acknowledgement bench: a short run at the rate of the exit check,
//! its data folder rules, its output key set and its argument refusals.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The keys of the bench's JSON line, exactly.
const KEYS: [&str; 19] = [
    "rate",
    "secs",
    "window_ms",
    "max_group",
    "acked",
    "busy",
    "errors",
    "groups",
    "group_p50",
    "group_max",
    "p50_ms",
    "p90_ms",
    "p99_ms",
    "p999_ms",
    "max_ms",
    "ack_before_sync",
    "lines",
    "chain_ok",
    "lateness_max_ms",
];

const FAULT_VAR: &str = "EAWF_ACKBENCH_FAULT_SYNC_AFTER";

fn ackbench(args: &[&str], dir: &Path, fault: Option<&str>) -> Result<Output, Box<dyn Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ackbench"));
    command.arg(dir).args(args).env_remove(FAULT_VAR);
    if let Some(after) = fault {
        command.env(FAULT_VAR, after);
    }
    Ok(command.output()?)
}

/// The one JSON line the bench printed.
fn line(output: &Output) -> Result<Value, Box<dyn Error>> {
    let stdout = String::from_utf8(output.stdout.clone())?;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "one line: {stdout:?}");
    Ok(serde_json::from_str(lines[0])?)
}

fn keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn ackbench_short_run_acknowledges_every_write_after_its_sync() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("data");
    let output = ackbench(&["1000", "1", "5", "256"], &dir, None)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = line(&output)?;
    assert_eq!(line["acked"], 1000);
    assert_eq!(line["busy"], 0);
    assert_eq!(line["errors"], 0);
    assert_eq!(line["ack_before_sync"], 0);
    assert_eq!(line["chain_ok"], true);
    // One `segment.open` header before the records.
    assert_eq!(line["lines"], 1001);
    assert!(line["groups"].as_u64().is_some_and(|groups| groups > 0));
    assert!(line["p99_ms"].as_f64().is_some());
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn ackbench_data_folder_non_empty_is_refused_with_exit_2_and_left_untouched() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("data");
    fs::create_dir(&dir)?;
    fs::write(dir.join("keep.txt"), "kept")?;
    let output = ackbench(&["100", "1", "5", "256"], &dir, None)?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let names: Vec<_> = fs::read_dir(&dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names, ["keep.txt"]);
    assert_eq!(fs::read_to_string(dir.join("keep.txt"))?, "kept");
    Ok(())
}

#[test]
fn ackbench_data_folder_that_is_a_file_is_refused_with_exit_2() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("data");
    fs::write(&file, "kept")?;
    let output = ackbench(&["100", "1", "5", "256"], &file, None)?;
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&file)?, "kept");
    Ok(())
}

#[test]
fn ackbench_data_folder_fresh_is_created_and_removed_with_the_exact_key_set() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("nested").join("data");
    let output = ackbench(&["50", "1", "5", "256"], &dir, None)?;
    assert_eq!(output.status.code(), Some(0));
    let line = line(&output)?;
    assert_eq!(keys(&line), KEYS.map(str::to_owned).into());
    assert_eq!(line["acked"], 50);
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn ackbench_data_folder_existing_empty_is_used_and_removed() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("data");
    fs::create_dir(&dir)?;
    let output = ackbench(&["1", "1", "5", "256"], &dir, None)?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(line(&output)?["acked"], 1);
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn ackbench_data_folder_is_removed_when_the_run_fails_midway() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("data");
    let output = ackbench(&["200", "1", "5", "256"], &dir, Some("2"))?;
    assert_eq!(output.status.code(), Some(1));
    let line = line(&output)?;
    assert_eq!(keys(&line), KEYS.map(str::to_owned).into());
    let acked = line["acked"].as_u64().unwrap_or(0);
    let errors = line["errors"].as_u64().unwrap_or(0);
    assert!(acked > 0, "the first groups commit: {line}");
    assert!(errors > 0, "later groups fail: {line}");
    assert_eq!(acked + errors, 200);
    // Failed groups are rolled back, so the chain holds what was acked.
    assert_eq!(line["chain_ok"], true);
    assert_eq!(line["lines"].as_u64(), Some(acked + 1));
    assert_eq!(line["ack_before_sync"], 0);
    assert!(!dir.exists());
    Ok(())
}

#[test]
fn ackbench_refuses_bad_arguments_with_exit_2_and_creates_nothing() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("data");
    for args in [
        &["1000", "1", "5"][..],
        &["1000", "1", "5", "256", "extra"],
        &["0", "1", "5", "256"],
        &["1000", "0", "5", "256"],
        &["-1", "1", "5", "256"],
        &["fast", "1", "5", "256"],
        &["18446744073709551615", "2", "5", "256"],
        &["1000", "1", "4", "256"],
        &["1000", "1", "5", "255"],
    ] {
        let output = ackbench(args, &dir, None)?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(!dir.exists(), "{args:?}");
    }
    let output = ackbench(&["1", "1", "5", "256"], &dir, Some("many"))?;
    assert_eq!(output.status.code(), Some(2));
    assert!(!dir.exists());
    Ok(())
}
