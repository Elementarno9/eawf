//! Perf check 5: the row of three short runs on the group-commit writer,
//! its verdict on early acknowledgements, slow runs and broken chains, and
//! the probe binary's argument refusals.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::process::Command;
use std::time::Duration;

use eawf_store::bench::{self, CHECK_5_THRESHOLD, FAULT_VAR, Outcome, Row, RowOutcome};
use serde_json::Value;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The keys of a perf row, exactly.
const ROW_KEYS: [&str; 4] = ["check", "threshold", "measured", "outcome"];

/// A finished run of 1,000 writes, each acknowledged after `latency`.
fn clean(latency: Duration) -> Outcome {
    Outcome {
        acked: 1_000,
        busy: 0,
        errors: 0,
        groups: vec![5; 200],
        latencies: vec![latency; 1_000],
        lateness_max: Duration::ZERO,
        ack_before_sync: 0,
        lines: 1_001,
        chain_ok: true,
    }
}

fn under() -> Outcome {
    clean(Duration::from_micros(74_999))
}

/// The row as `cargo xtask perf` reads it: one JSON line.
fn printed(row: &Row) -> Result<Value, Box<dyn Error>> {
    let line = serde_json::to_string(row)?;
    assert_eq!(line.lines().count(), 1, "one line: {line}");
    Ok(serde_json::from_str(&line)?)
}

fn assert_check_5_row(line: &Value) {
    let keys: BTreeSet<&str> = line
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(keys, ROW_KEYS.into());
    assert_eq!(line["check"], 5);
    assert_eq!(line["threshold"], CHECK_5_THRESHOLD);
}

#[test]
fn perf_c5_threshold_is_the_pinned_text() {
    assert_eq!(
        CHECK_5_THRESHOLD,
        "acknowledgement p99 under 75 ms in each of 3 runs at 1,000 writes per second for 10 s"
    );
}

#[test]
fn perf_c5_three_short_runs_print_one_row_judged_on_their_measurements() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path().join("perf-c5");
    let runs = bench::check_5_runs(&root, 1, None);
    assert_eq!(runs.len(), 3);
    for run in &runs {
        let run = run.as_ref().ok_or("every run finishes")?;
        assert_eq!(run.acked, 1_000);
        assert_eq!(run.busy + run.errors, 0);
        assert_eq!(run.ack_before_sync, 0);
        assert!(run.chain_ok);
        // One `segment.open` header before the records.
        assert_eq!(run.lines, 1_001);
    }
    assert!(!root.exists());

    // The wall-clock bound is the acceptance run's to prove; here the row
    // must carry the measured p99s and judge them by the threshold.
    let row = bench::check_5_row(&runs);
    let line = printed(&row)?;
    assert_check_5_row(&line);
    let under: Vec<bool> = runs
        .iter()
        .flatten()
        .map(|run| run.p99().is_some_and(|p99| p99 < Duration::from_millis(75)))
        .collect();
    let expected = if under.iter().all(|under| *under) {
        RowOutcome::Pass
    } else {
        RowOutcome::Fail
    };
    assert_eq!(row.outcome, expected, "{}", row.measured);
    // Each run judged alone, so one slow run cannot hide a wrong verdict
    // on the others.
    for run in runs.iter().flatten() {
        let alone = bench::check_5_row(&[Some(run.clone()), Some(run.clone()), Some(run.clone())]);
        let under = run.p99().is_some_and(|p99| p99 < Duration::from_millis(75));
        assert_eq!(
            alone.outcome == RowOutcome::Pass,
            under,
            "{}",
            alone.measured
        );
    }
    let measured = row.measured.as_str();
    let p99s = measured
        .strip_prefix("p99 ")
        .and_then(|rest| rest.strip_suffix(" ms; ack_before_sync 0"))
        .ok_or_else(|| format!("measured: {measured}"))?;
    let p99s: Vec<f64> = p99s.split(", ").map(str::parse).collect::<Result<_, _>>()?;
    assert_eq!(p99s.len(), 3, "{measured}");
    assert!(p99s.iter().all(|p99| *p99 > 0.0), "{measured}");
    Ok(())
}

#[test]
fn perf_c5_fault_seam_failing_syncs_fails_the_row_and_removes_the_runs() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path().join("perf-c5");
    let row = bench::check_5_row(&bench::check_5_runs(&root, 1, Some(2)));
    assert_check_5_row(&printed(&row)?);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert!(
        row.measured
            .contains("; ack_before_sync 0; unacknowledged "),
        "{}",
        row.measured
    );
    assert!(
        !row.measured.contains("chain_unverified"),
        "{}",
        row.measured
    );
    assert!(!root.exists());
    Ok(())
}

#[test]
fn perf_c5_p99_at_75_ms_in_one_run_fails_and_just_under_passes() -> TestResult {
    let at = clean(Duration::from_millis(75));
    let row = bench::check_5_row(&[Some(under()), Some(at), Some(under())]);
    assert_check_5_row(&printed(&row)?);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(row.measured, "p99 74.999, 75, 74.999 ms; ack_before_sync 0");

    let row = bench::check_5_row(&[Some(under()), Some(under()), Some(under())]);
    assert_eq!(row.outcome, RowOutcome::Pass);
    assert_eq!(
        row.measured,
        "p99 74.999, 74.999, 74.999 ms; ack_before_sync 0"
    );
    Ok(())
}

#[test]
fn perf_c5_p99_ranks_the_slowest_one_percent_out() {
    // The 10 slowest of 1,000 writes sit past the nearest-rank p99.
    let mut run = clean(Duration::from_millis(1));
    for latency in run.latencies.iter_mut().skip(990) {
        *latency = Duration::from_millis(500);
    }
    let row = bench::check_5_row(&[Some(under()), Some(run.clone()), Some(under())]);
    assert_eq!(row.outcome, RowOutcome::Pass, "{}", row.measured);
    run.latencies[989] = Duration::from_millis(500);
    let row = bench::check_5_row(&[Some(under()), Some(run), Some(under())]);
    assert_eq!(row.outcome, RowOutcome::Fail, "{}", row.measured);
}

#[test]
fn perf_c5_one_acknowledgement_before_its_sync_fails_the_row() -> TestResult {
    let early = Outcome {
        ack_before_sync: 1,
        ..under()
    };
    let row = bench::check_5_row(&[Some(under()), Some(under()), Some(early)]);
    assert_check_5_row(&printed(&row)?);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(
        row.measured,
        "p99 74.999, 74.999, 74.999 ms; ack_before_sync 1"
    );
    Ok(())
}

#[test]
fn perf_c5_unverified_chain_fails_the_row() {
    let broken = Outcome {
        chain_ok: false,
        ..under()
    };
    let row = bench::check_5_row(&[Some(broken), Some(under()), Some(under())]);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(
        row.measured,
        "p99 74.999, 74.999, 74.999 ms; ack_before_sync 0; chain_unverified 1"
    );
}

#[test]
fn perf_c5_unacknowledged_write_fails_the_row() {
    let refused = Outcome {
        busy: 1,
        errors: 2,
        ..under()
    };
    let row = bench::check_5_row(&[Some(under()), Some(refused), Some(under())]);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(
        row.measured,
        "p99 74.999, 74.999, 74.999 ms; ack_before_sync 0; unacknowledged 3"
    );
}

#[test]
fn perf_c5_unfinished_or_missing_run_fails_the_row() {
    let silent = Outcome {
        acked: 0,
        errors: 1_000,
        latencies: Vec::new(),
        ..under()
    };
    let row = bench::check_5_row(&[Some(under()), None, Some(silent)]);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(
        row.measured,
        "p99 74.999, none, none ms; ack_before_sync 0; unacknowledged 1000"
    );
    let short: [&[Option<Outcome>]; 2] = [&[], &[Some(under()), Some(under())]];
    for runs in short {
        assert_eq!(bench::check_5_row(runs).outcome, RowOutcome::Fail);
    }
}

#[test]
fn perf_c5_occupied_root_fails_every_run_and_is_left_untouched() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path().join("perf-c5");
    fs::create_dir(&root)?;
    fs::write(root.join("keep.txt"), "kept")?;
    let runs = bench::check_5_runs(&root, 1, None);
    assert_eq!(runs, [None, None, None]);
    let row = bench::check_5_row(&runs);
    assert_check_5_row(&printed(&row)?);
    assert_eq!(row.outcome, RowOutcome::Fail);
    assert_eq!(row.measured, "p99 none, none, none ms; ack_before_sync 0");
    assert_eq!(fs::read_to_string(root.join("keep.txt"))?, "kept");
    assert_eq!(fs::read_dir(&root)?.count(), 1);
    Ok(())
}

#[test]
fn perf_c5_binary_refuses_any_argument_but_json_with_exit_2() -> TestResult {
    let home = tempfile::tempdir()?;
    let refused: [&[&str]; 4] = [&[], &["--text"], &["--json", "extra"], &["json"]];
    for args in refused {
        let output = Command::new(env!("CARGO_BIN_EXE_perf-c5"))
            .args(args)
            .env("HOME", home.path())
            .env_remove(FAULT_VAR)
            .output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_perf-c5"))
        .arg("--json")
        .env("HOME", home.path())
        .env(FAULT_VAR, "many")
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read_dir(home.path())?.count(), 0);
    Ok(())
}
