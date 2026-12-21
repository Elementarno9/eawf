//! Every check `cargo xtask perf` measures has its probe binary in the
//! workspace, so no row of a full run reads `not_built`. The check list
//! comes from the command's own table through `measure`; the probe here
//! looks binaries up in `cargo metadata` as the command does, and runs
//! none of them.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use xtask::perf::{Args, Probe, ProbeOutput, Row, measure};

/// Answers `not_built` for a check with no `perf-c<N>` binary in the
/// workspace and `probe_error` for one with a binary, which it does not
/// run.
struct BuiltBins(BTreeSet<String>);

impl Probe for BuiltBins {
    fn measure(&self, check: u8) -> ProbeOutput {
        if self.0.contains(&format!("perf-c{check}")) {
            ProbeOutput::Failed
        } else {
            ProbeOutput::NotBuilt
        }
    }
}

/// The names of every binary target of the workspace's packages.
fn workspace_bins() -> Result<BTreeSet<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .context("start cargo metadata")?;
    ensure!(
        output.status.success(),
        "cargo metadata exited with {}",
        output.status
    );
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    Ok(metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|package| package["targets"].as_array())
        .flatten()
        .filter(|target| {
            target["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|target| target["name"].as_str().map(str::to_owned))
        .collect())
}

#[test]
fn perf_rows_all_built_every_check_has_a_probe_binary() -> Result<()> {
    let args = Args {
        check: Vec::new(),
        json: true,
        out: None,
        budgets: false,
        lanes: Vec::new(),
        runner_minutes: Vec::new(),
    };
    let mut stdout = Vec::new();
    measure(&args, &BuiltBins(workspace_bins()?), &mut stdout)?;
    let rows: Vec<Row> = String::from_utf8(stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), 10);
    let unbuilt: Vec<u8> = rows
        .iter()
        .filter(|row| row.measured == "not_built")
        .map(|row| row.check)
        .collect();
    assert_eq!(
        unbuilt,
        Vec::<u8>::new(),
        "checks without a perf-c<N> binary"
    );
    Ok(())
}

#[test]
fn perf_rows_all_built_reports_a_check_whose_binary_is_missing() -> Result<()> {
    let mut bins = workspace_bins()?;
    assert!(bins.remove("perf-c5"), "the workspace defines perf-c5");
    let mut stdout = Vec::new();
    let args = Args {
        check: vec![5],
        json: true,
        out: None,
        budgets: false,
        lanes: Vec::new(),
        runner_minutes: Vec::new(),
    };
    measure(&args, &BuiltBins(bins), &mut stdout)?;
    let row: Row = serde_json::from_str(String::from_utf8(stdout)?.trim_end())?;
    assert_eq!((row.check, row.measured.as_str()), (5, "not_built"));
    Ok(())
}
