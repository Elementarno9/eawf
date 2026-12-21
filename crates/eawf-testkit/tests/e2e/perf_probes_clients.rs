//! The client perf probes, run as built against the built `eawfd`, `eawf`
//! and `eawf-hook`: each prints one JSON row with its check's pinned
//! threshold and passes, and fails once its scenario is planted to break
//! by one stub binary in the bin folder: a slow hook, a client that lets a
//! routed write through, a client that changes a state file, and a hook
//! that reaches no supervisor.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;

use eawf_layout::process::command;
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The keys of a perf row, exactly.
const ROW_KEYS: [&str; 4] = ["check", "threshold", "measured", "outcome"];

/// The client probe binaries and their check numbers.
const PROBES: [(&str, u8); 4] = [
    (env!("CARGO_BIN_EXE_perf-c4"), 4),
    (env!("CARGO_BIN_EXE_perf-c8"), 8),
    (env!("CARGO_BIN_EXE_perf-c9"), 9),
    (env!("CARGO_BIN_EXE_perf-c11"), 11),
];

/// The shipped binaries a probe drives, with their packages.
const SHIPPED: [(&str, &str); 3] = [
    ("eawf-hub", "eawfd"),
    ("eawf-cli", "eawf"),
    ("eawf-hook", "eawf-hook"),
];

/// The per-user roots `cargo xtask perf` points into a probe's temporary
/// home.
const XDG_ROOTS: [&str; 4] = [
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
];

/// Builds the shipped binaries once per process with the Cargo running the
/// tests, in its target folder, and returns the folder holding them.
fn bin_dir() -> Result<PathBuf, Box<dyn Error>> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut build = command(cargo);
            build.args(["build", "--locked", "--message-format=json"]);
            for (package, bin) in SHIPPED {
                build.args(["-p", package, "--bin", bin]);
            }
            let output = build
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdin(Stdio::null())
                .stderr(Stdio::inherit())
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(format!("cargo build exited with {}", output.status));
            }
            let folders: BTreeSet<PathBuf> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|message| {
                    message["reason"] == "compiler-artifact"
                        && SHIPPED
                            .iter()
                            .any(|(_, bin)| message["target"]["name"] == *bin)
                })
                .filter_map(|message| {
                    Path::new(message["executable"].as_str()?)
                        .parent()
                        .map(Path::to_path_buf)
                })
                .collect();
            let folder = folders
                .first()
                .cloned()
                .ok_or("cargo built no shipped binary")?;
            if folders.len() != 1 {
                return Err(format!("the shipped binaries lie apart: {folders:?}"));
            }
            for (_, bin) in SHIPPED {
                if !folder.join(bin).is_file() {
                    return Err(format!("cargo built no {bin}"));
                }
            }
            Ok(folder)
        })
        .clone()
        .map_err(Into::into)
}

/// A bin folder holding links to the built binaries, but for `planted`,
/// which is a shell script that runs `step` and then the built one.
fn planted(planted: &str, step: &str) -> Result<TempDir, Box<dyn Error>> {
    let built = bin_dir()?;
    let dir = tempfile::Builder::new().prefix("eawf-planted-").tempdir()?;
    for (_, bin) in SHIPPED {
        let real = built.join(bin);
        let path = dir.path().join(bin);
        if bin == planted {
            fs::write(
                &path,
                format!("#!/bin/sh\n{step}\nexec '{}' \"$@\"\n", real.display()),
            )?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        } else {
            std::os::unix::fs::symlink(real, path)?;
        }
    }
    Ok(dir)
}

/// Runs `probe --json` with `bin_dir` as its bin folder, in a temporary
/// home holding every per-user root, as `cargo xtask perf` runs it.
fn run_probe(probe: &str, bin_dir: &Path) -> Result<Output, Box<dyn Error>> {
    let home = tempfile::Builder::new().prefix("eawf-probe-").tempdir()?;
    let mut run = command(probe);
    run.arg("--json")
        .env("EAWF_PERF_BIN_DIR", bin_dir)
        .env("HOME", home.path())
        .env_remove("EAWF_HOME")
        .env_remove("EAWF_INSTANCE")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    for root in XDG_ROOTS {
        let path = home.path().join(root);
        fs::create_dir(&path)?;
        run.env(root, path);
    }
    Ok(run.output()?)
}

/// The thresholds of the check table of `cargo xtask perf`, by check
/// number, read from its source.
fn pinned_thresholds() -> Result<BTreeMap<u8, String>, Box<dyn Error>> {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../xtask/src/perf/checks.rs"),
    )?;
    let mut pinned = BTreeMap::new();
    for entry in source.split("number: ").skip(1) {
        let Some((number, rest)) = entry.split_once(',') else {
            continue;
        };
        let Some((_, rest)) = rest.split_once("threshold: \"") else {
            continue;
        };
        let Some((threshold, _)) = rest.split_once('"') else {
            continue;
        };
        pinned.insert(number.trim().parse()?, threshold.to_owned());
    }
    Ok(pinned)
}

/// Asserts that `output` is one JSON row of `check` with its pinned
/// threshold, a measured value and `outcome`, with exit status 0 for a
/// pass and 1 for a fail, and returns the measured value.
fn assert_row(output: &Output, check: u8, outcome: &str) -> Result<String, Box<dyn Error>> {
    let stdout = String::from_utf8(output.stdout.clone())?;
    assert_eq!(stdout.lines().count(), 1, "one line: {stdout}");
    let row: Value = serde_json::from_str(&stdout)?;
    let keys: BTreeSet<&str> = row
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(keys, ROW_KEYS.into(), "{stdout}");
    assert_eq!(row["check"], check, "{stdout}");
    let pinned = pinned_thresholds()?;
    assert_eq!(
        row["threshold"].as_str(),
        pinned.get(&check).map(String::as_str),
        "{stdout}"
    );
    let measured = row["measured"].as_str().unwrap_or_default().to_owned();
    assert!(
        measured.chars().any(|c| c.is_ascii_digit()) && !measured.starts_with("probe failed"),
        "a measured value: {stdout}"
    );
    assert_eq!(row["outcome"], outcome, "{stdout}");
    let status = if outcome == "pass" { 0 } else { 1 };
    assert_eq!(output.status.code(), Some(status), "{stdout}");
    Ok(measured)
}

// ------------------------------------------------------------- check 4

#[test]
fn perf_probes_clients_c4_passes_and_fails_with_a_slow_hook() -> TestResult {
    let measured = assert_row(&run_probe(PROBES[0].0, &bin_dir()?)?, 4, "pass")?;
    assert!(
        measured.contains("over 100 runs, 0 nonzero exits, 0 health rows"),
        "{measured}"
    );
    let slow = planted("eawf-hook", "sleep 0.03")?;
    assert_row(&run_probe(PROBES[0].0, slow.path())?, 4, "fail")?;
    Ok(())
}

// ------------------------------------------------------------- check 8

#[test]
fn perf_probes_clients_c8_passes_and_fails_on_a_routed_write() -> TestResult {
    let measured = assert_row(&run_probe(PROBES[1].0, &bin_dir()?)?, 8, "pass")?;
    assert_eq!(measured, "7 of 7 isolation checks held");
    // The forced mutation loses its routing mark, so it is routed to the
    // owner and written there instead of being refused.
    let routed = planted("eawf", "unset EAWF_ROUTED")?;
    let measured = assert_row(&run_probe(PROBES[1].0, routed.path())?, 8, "fail")?;
    assert_eq!(
        measured,
        "6 of 7 isolation checks held; broken: a dev mutation in ABC with routing forced off exits 3 repo_owned_by_instance"
    );
    Ok(())
}

// ------------------------------------------------------------- check 9

/// Splits a check 9 measurement into its claimed and unclaimed parts.
fn c9_parts(measured: &str) -> Result<(&str, &str), Box<dyn Error>> {
    let rest = measured
        .strip_prefix("claimed: ")
        .ok_or_else(|| format!("no claimed part: {measured}"))?;
    Ok(rest
        .split_once("; unclaimed: ")
        .ok_or_else(|| format!("no unclaimed part: {measured}"))?)
}

#[test]
fn perf_probes_clients_c9_passes_and_fails_on_a_changed_state_file() -> TestResult {
    let measured = assert_row(&run_probe(PROBES[2].0, &bin_dir()?)?, 9, "pass")?;
    let (claimed, unclaimed) = c9_parts(&measured)?;
    for part in [claimed, unclaimed] {
        assert!(
            part.starts_with("exit 6 with store_format_newer, 0 of "),
            "{measured}"
        );
    }
    let changing = planted(
        "eawf",
        "printf x >> \"$(find .ea -type f | sort | head -n 1)\"",
    )?;
    let measured = assert_row(&run_probe(PROBES[2].0, changing.path())?, 9, "fail")?;
    let (claimed, unclaimed) = c9_parts(&measured)?;
    for part in [claimed, unclaimed] {
        assert!(
            part.starts_with("exit 6 with store_format_newer, 1 of "),
            "{measured}"
        );
    }
    Ok(())
}

#[test]
fn perf_probes_clients_c9_fails_on_a_changed_unclaimed_tree_alone() -> TestResult {
    // Only the tree with no owner file changes, as it would if the hub
    // claimed it before checking its format.
    let changing = planted(
        "eawf",
        "find .ea -name owner.json | grep -q . || printf x >> \"$(find .ea -type f | sort | head -n 1)\"",
    )?;
    let measured = assert_row(&run_probe(PROBES[2].0, changing.path())?, 9, "fail")?;
    let (claimed, unclaimed) = c9_parts(&measured)?;
    assert!(
        claimed.starts_with("exit 6 with store_format_newer, 0 of "),
        "{measured}"
    );
    assert!(
        unclaimed.starts_with("exit 6 with store_format_newer, 1 of "),
        "{measured}"
    );
    Ok(())
}

// ------------------------------------------------------------ check 11

#[test]
fn perf_probes_clients_c11_passes_and_fails_without_a_supervisor() -> TestResult {
    let measured = assert_row(&run_probe(PROBES[3].0, &bin_dir()?)?, 11, "pass")?;
    assert_eq!(
        measured,
        "100 hook events, 0 nonzero exits, 0 health rows (0 hub_unreachable), hub started by an event"
    );
    // The hook runs against a copy of the hub home whose socket nothing
    // holds.
    let unsupervised = planted(
        "eawf-hook",
        "copy=\"$0.home\"\nmkdir -p \"$copy\"\ncp \"$EAWF_HOME/instance.json\" \"$EAWF_HOME/registry.json\" \"$copy/\"\nEAWF_HOME=\"$copy\"\nexport EAWF_HOME",
    )?;
    let measured = assert_row(&run_probe(PROBES[3].0, unsupervised.path())?, 11, "fail")?;
    assert!(measured.ends_with("hub never started"), "{measured}");
    Ok(())
}

// ------------------------------------------------------------ error paths

#[test]
fn perf_probes_clients_binaries_refuse_a_bad_command_line_with_exit_2() -> TestResult {
    for (probe, check) in PROBES {
        let bare = command(probe)
            .env("EAWF_PERF_BIN_DIR", "unused")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        assert_eq!(
            bare.status.code(),
            Some(2),
            "perf-c{check} with no argument"
        );
        assert!(bare.stdout.is_empty(), "perf-c{check} prints no row");
        let no_bin_dir = command(probe)
            .arg("--json")
            .env_remove("EAWF_PERF_BIN_DIR")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        assert_eq!(
            no_bin_dir.status.code(),
            Some(2),
            "perf-c{check} without EAWF_PERF_BIN_DIR"
        );
        assert!(no_bin_dir.stdout.is_empty(), "perf-c{check} prints no row");
    }
    Ok(())
}

#[test]
fn perf_probes_clients_binaries_fail_one_row_on_an_empty_bin_folder() -> TestResult {
    let empty = tempfile::Builder::new()
        .prefix("eawf-empty-bin-")
        .tempdir()?;
    for (probe, check) in PROBES {
        let output = run_probe(probe, empty.path())?;
        let row: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(row["check"], check);
        assert_eq!(row["outcome"], "fail");
        assert!(
            row["measured"]
                .as_str()
                .is_some_and(|measured| measured.starts_with("probe failed")),
            "{row}"
        );
        assert_eq!(output.status.code(), Some(1), "{row}");
    }
    Ok(())
}
