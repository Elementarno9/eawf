//! Tests of `cargo xtask perf`: the ten check rows, the probe contract and
//! the digest of the `--out` file. In-process tests use a fake probe; the
//! binary tests run against this workspace and select every check but the
//! probed ones, so they build and run no probe.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use xtask::perf::{Args, Outcome, Probe, ProbeOutput, Row, measure};

/// The checks and thresholds `cargo xtask perf` must print, in order.
const PINNED: [(u8, &str); 10] = [
    (1, "cold bind under 100 ms"),
    (2, "ready under 1 s with the page cache evicted"),
    (
        3,
        "ping p99 under 10 ms over 1,000 pings during a 4 s write flood",
    ),
    (4, "hook p95 under 20 ms over 100 runs"),
    (
        5,
        "acknowledgement p99 under 75 ms in each of 3 runs at 1,000 writes per second for 10 s",
    ),
    (
        6,
        "idle RSS under 30 MB unloaded and under 256 MB loaded, CPU under 0.5% over 10 idle minutes",
    ),
    (
        7,
        "at most 2 Tokio workers plus 16 blocking threads and exactly 1 inotify instance",
    ),
    (8, "instance isolation holds"),
    (
        9,
        "exit 6 with store_format_newer and every file under .ea/ unchanged",
    ),
    (
        11,
        "no hub_unreachable row after 100 hook events on a stopped hub",
    ),
];

/// A probe that answers from a table and records which checks it was asked
/// for; a check missing from the table has no probe binary.
#[derive(Default)]
struct FakeProbe {
    outputs: BTreeMap<u8, ProbeOutput>,
    asked: RefCell<Vec<u8>>,
}

impl FakeProbe {
    fn with(outputs: impl IntoIterator<Item = (u8, ProbeOutput)>) -> Self {
        Self {
            outputs: outputs.into_iter().collect(),
            asked: RefCell::default(),
        }
    }
}

impl Probe for FakeProbe {
    fn measure(&self, check: u8) -> ProbeOutput {
        self.asked.borrow_mut().push(check);
        self.outputs
            .get(&check)
            .cloned()
            .unwrap_or(ProbeOutput::NotBuilt)
    }
}

fn json_args(checks: &[u8], out: Option<PathBuf>) -> Args {
    Args {
        check: checks.to_vec(),
        json: true,
        out,
        budgets: false,
        lanes: Vec::new(),
        runner_minutes: Vec::new(),
    }
}

fn threshold(check: u8) -> String {
    PINNED
        .iter()
        .find(|(number, _)| *number == check)
        .map(|(_, threshold)| (*threshold).to_owned())
        .unwrap_or_default()
}

fn passing_row(check: u8, measured: &str) -> Row {
    Row {
        check,
        threshold: threshold(check),
        measured: measured.to_owned(),
        outcome: Outcome::Pass,
    }
}

fn printed(row: &Row) -> Result<ProbeOutput> {
    Ok(ProbeOutput::Printed(format!(
        "{}\n",
        serde_json::to_string(row)?
    )))
}

fn run_measure(args: &Args, probe: &FakeProbe) -> Result<(Outcome, String)> {
    let mut stdout = Vec::new();
    let outcome = measure(args, probe, &mut stdout)?;
    Ok((outcome, String::from_utf8(stdout)?))
}

fn parse_rows(text: &str) -> Result<Vec<Row>> {
    text.lines()
        .map(|line| serde_json::from_str(line).with_context(|| format!("parse row {line}")))
        .collect()
}

/// The checks this workspace has a probe binary for; a binary test that
/// selected one would build it and run its full measurement.
const PROBED: [u8; 6] = [1, 2, 3, 5, 6, 7];

/// The `--check` arguments of every check without a probe binary.
fn unprobed_check_args() -> Vec<String> {
    PINNED
        .iter()
        .filter(|(check, _)| !PROBED.contains(check))
        .flat_map(|(check, _)| ["--check".to_owned(), check.to_string()])
        .collect()
}

fn assert_ten_unbuilt_rows(rows: &[Row]) {
    assert_unbuilt_rows(rows, |_| true);
}

fn assert_unprobed_rows_unbuilt(rows: &[Row]) {
    assert_unbuilt_rows(rows, |check| !PROBED.contains(&check));
}

fn assert_unbuilt_rows(rows: &[Row], selected: impl Fn(u8) -> bool) {
    let expected: Vec<Row> = PINNED
        .iter()
        .filter(|(check, _)| selected(*check))
        .map(|(check, threshold)| Row {
            check: *check,
            threshold: (*threshold).to_owned(),
            measured: "not_built".to_owned(),
            outcome: Outcome::Fail,
        })
        .collect();
    assert_eq!(rows, expected);
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Splits `stdout` into the rows and the digest named on its last line.
fn split_digest(stdout: &str) -> Result<(&str, &str)> {
    let body = stdout.strip_suffix('\n').context("stdout ends a line")?;
    let (rows, last) = body.rsplit_once('\n').unwrap_or(("", body));
    let digest = last
        .strip_prefix("sha256:")
        .context("the last line names a sha256 digest")?;
    assert_eq!(digest.len(), 64, "a sha256 digest has 64 hex digits");
    assert!(
        digest
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "the digest is lower-case hex: {digest}"
    );
    Ok((rows, digest))
}

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn xtask_perf(args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("perf")
        .args(args)
        .current_dir(workspace_root()?)
        .output()
        .context("start the xtask binary")
}

#[test]
fn perf_ten_rows_carry_the_pinned_thresholds_and_fail_unbuilt_probes() -> Result<()> {
    let probe = FakeProbe::default();
    let (outcome, stdout) = run_measure(&json_args(&[], None), &probe)?;
    assert_ten_unbuilt_rows(&parse_rows(&stdout)?);
    assert_eq!(outcome, Outcome::Fail);
    assert_eq!(outcome.exit_status(), 1);
    assert_eq!(*probe.asked.borrow(), [1, 2, 3, 4, 5, 6, 7, 8, 9, 11]);
    Ok(())
}

#[test]
fn perf_checks_workspace_reports_every_unprobed_check_not_built() -> Result<()> {
    let mut args = vec!["--json".to_owned()];
    args.extend(unprobed_check_args());
    let output = xtask_perf(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    assert_eq!(output.status.code(), Some(1), "an unbuilt probe fails");
    assert_unprobed_rows_unbuilt(&parse_rows(&String::from_utf8(output.stdout)?)?);
    Ok(())
}

#[test]
fn perf_ten_rows_text_table_prints_one_line_per_check() -> Result<()> {
    let args = Args {
        check: Vec::new(),
        json: false,
        out: None,
        budgets: false,
        lanes: Vec::new(),
        runner_minutes: Vec::new(),
    };
    let (_, stdout) = run_measure(&args, &FakeProbe::default())?;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 10);
    for (line, (check, threshold)) in lines.iter().zip(PINNED) {
        assert_eq!(
            *line,
            format!("check {check:>2}  fail  not_built  (threshold: {threshold})")
        );
    }
    Ok(())
}

#[test]
fn perf_probe_contract_copies_a_passing_row_through() -> Result<()> {
    let row = passing_row(4, "p95 12.5 ms");
    let probe = FakeProbe::with([(4, printed(&row)?)]);
    let (outcome, stdout) = run_measure(&json_args(&[4], None), &probe)?;
    assert_eq!(parse_rows(&stdout)?, [row]);
    assert_eq!(outcome, Outcome::Pass);
    assert_eq!(outcome.exit_status(), 0);
    assert_eq!(*probe.asked.borrow(), [4]);
    Ok(())
}

#[test]
fn perf_probe_contract_copies_a_failing_row_through() -> Result<()> {
    let row = Row {
        outcome: Outcome::Fail,
        ..passing_row(11, "3 hub_unreachable rows")
    };
    let probe = FakeProbe::with([(11, printed(&row)?)]);
    let (outcome, stdout) = run_measure(&json_args(&[11], None), &probe)?;
    assert_eq!(parse_rows(&stdout)?, [row]);
    assert_eq!(outcome.exit_status(), 1);
    Ok(())
}

#[test]
fn perf_probe_contract_flags_malformed_output_as_probe_error() -> Result<()> {
    let valid = serde_json::to_string(&passing_row(4, "p95 12.5 ms"))?;
    let malformed = [
        String::new(),
        "not json".to_owned(),
        valid.replace("\"pass\"", "\"maybe\""),
        valid.replace(",\"outcome\":\"pass\"", ""),
        valid.replace("}", ",\"extra\":1}"),
        format!("{valid}\n{valid}"),
        serde_json::to_string(&passing_row(3, "p99 1 ms"))?.replace("\"check\":3", "\"check\":4"),
        serde_json::to_string(&Row {
            check: 3,
            ..passing_row(4, "p95 12.5 ms")
        })?,
        serde_json::to_string(&Row {
            threshold: "hook p95 under 200 ms over 100 runs".to_owned(),
            ..passing_row(4, "p95 120 ms")
        })?,
    ];
    let outputs = malformed
        .into_iter()
        .map(ProbeOutput::Printed)
        .chain([ProbeOutput::Failed]);
    for output in outputs {
        let probe = FakeProbe::with([(4, output.clone())]);
        let (outcome, stdout) = run_measure(&json_args(&[4], None), &probe)?;
        let expected = Row {
            measured: "probe_error".to_owned(),
            outcome: Outcome::Fail,
            ..passing_row(4, "")
        };
        assert_eq!(parse_rows(&stdout)?, [expected], "probe output {output:?}");
        assert_eq!(outcome.exit_status(), 1, "probe output {output:?}");
    }
    Ok(())
}

#[test]
fn perf_probe_contract_fails_when_one_selected_check_fails() -> Result<()> {
    let probe = FakeProbe::with([(4, printed(&passing_row(4, "p95 12.5 ms"))?)]);
    let (outcome, stdout) = run_measure(&json_args(&[4, 8], None), &probe)?;
    let rows = parse_rows(&stdout)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter().map(|row| row.outcome).collect::<Vec<_>>(),
        [Outcome::Pass, Outcome::Fail]
    );
    assert_eq!(outcome.exit_status(), 1);
    Ok(())
}

#[test]
fn perf_probe_contract_passes_when_every_selected_check_passes() -> Result<()> {
    let probe = FakeProbe::with(
        PINNED
            .iter()
            .map(|(check, _)| Ok((*check, printed(&passing_row(*check, "ok"))?)))
            .collect::<Result<Vec<_>>>()?,
    );
    let (outcome, stdout) = run_measure(&json_args(&[], None), &probe)?;
    assert_eq!(parse_rows(&stdout)?.len(), 10);
    assert_eq!(outcome.exit_status(), 0);
    Ok(())
}

#[test]
fn perf_probe_contract_runs_each_selected_check_once_in_table_order() -> Result<()> {
    let probe = FakeProbe::default();
    let (_, stdout) = run_measure(&json_args(&[11, 1, 11], None), &probe)?;
    let checks: Vec<u8> = parse_rows(&stdout)?.iter().map(|row| row.check).collect();
    assert_eq!(checks, [1, 11]);
    assert_eq!(*probe.asked.borrow(), [1, 11]);
    Ok(())
}

#[test]
fn perf_probe_contract_exits_2_on_a_check_outside_the_ten() -> Result<()> {
    for value in ["99", "10", "0", "12", "256", "-1", "four", ""] {
        let output = xtask_perf(&["--check", "4", &format!("--check={value}")])?;
        assert_eq!(output.status.code(), Some(2), "--check={value}");
        assert!(output.stdout.is_empty(), "--check={value} prints no row");
    }
    let output = xtask_perf(&["--check", "4", "--check", "99"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn perf_out_digest_matches_the_written_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join(".ea/local/perf/s1.jsonl");
    let probe = FakeProbe::with([(4, printed(&passing_row(4, "p95 12.5 ms"))?)]);
    let (_, stdout) = run_measure(&json_args(&[], Some(out.clone())), &probe)?;
    let (rows, digest) = split_digest(&stdout)?;
    let written = fs::read(&out)?;
    assert_eq!(digest, hex_sha256(&written));
    assert_eq!(String::from_utf8(written)?, format!("{rows}\n"));
    assert_eq!(parse_rows(rows)?.len(), 10);
    Ok(())
}

#[test]
fn perf_out_digest_writes_json_rows_under_the_text_table() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("perf.jsonl");
    let args = Args {
        check: vec![9],
        json: false,
        out: Some(out.clone()),
        budgets: false,
        lanes: Vec::new(),
        runner_minutes: Vec::new(),
    };
    let (_, stdout) = run_measure(&args, &FakeProbe::default())?;
    let (table, digest) = split_digest(&stdout)?;
    assert!(table.starts_with("check  9  fail  not_built"), "{table}");
    let written = fs::read(&out)?;
    assert_eq!(digest, hex_sha256(&written));
    let rows = parse_rows(&String::from_utf8(written)?)?;
    assert_eq!(rows.iter().map(|row| row.check).collect::<Vec<_>>(), [9]);
    Ok(())
}

#[test]
fn perf_out_digest_from_the_binary_matches_the_written_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("perf.jsonl");
    let out_arg = out.to_str().context("the temporary path is UTF-8")?;
    let mut args = vec!["--json".to_owned(), "--out".to_owned(), out_arg.to_owned()];
    args.extend(unprobed_check_args());
    let output = xtask_perf(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout)?;
    let (rows, digest) = split_digest(&stdout)?;
    let written = fs::read(&out)?;
    assert_eq!(digest, hex_sha256(&written));
    assert_eq!(String::from_utf8(written)?, format!("{rows}\n"));
    assert_unprobed_rows_unbuilt(&parse_rows(rows)?);
    Ok(())
}

#[test]
fn perf_out_digest_refuses_an_out_path_that_is_a_folder() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let args = json_args(&[1], Some(dir.path().to_owned()));
    let mut stdout = Vec::new();
    assert!(measure(&args, &FakeProbe::default(), &mut stdout).is_err());
    assert!(
        !String::from_utf8(stdout)?.contains("sha256:"),
        "no digest is printed for a file that was not written"
    );
    Ok(())
}
