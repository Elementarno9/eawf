//! `cargo xtask perf --budgets` and `--runner-minutes`: the six build-time
//! budget rows, the lane rows read from run job lists, and the runner-time
//! sum. Local timings come from a fake timer, so no test depends on the
//! speed of the machine; the run files are synthetic.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use xtask::perf::budgets::{LocalBudget, Timer, measure};
use xtask::perf::lanes::print_runner_minutes;
use xtask::perf::{Args, Outcome};

/// A timer that returns preset durations and records what it was asked.
struct FakeTimer {
    timings: BTreeMap<u8, Result<Duration, String>>,
    asked: RefCell<Vec<LocalBudget>>,
}

fn budget_index(budget: LocalBudget) -> u8 {
    match budget {
        LocalBudget::CheckAfterEdit => 0,
        LocalBudget::NextestOneCrate => 1,
        LocalBudget::ColdWorkspaceCheck => 2,
        LocalBudget::ColdReleaseBuild => 3,
    }
}

impl FakeTimer {
    fn with(timings: [Result<Duration, String>; 4]) -> Self {
        Self {
            timings: (0..).zip(timings).collect(),
            asked: RefCell::new(Vec::new()),
        }
    }

    fn passing() -> Self {
        Self::with([
            Ok(Duration::from_secs(12)),
            Ok(Duration::from_secs(45)),
            Ok(Duration::from_secs(200)),
            Ok(Duration::from_secs(500)),
        ])
    }
}

impl Timer for FakeTimer {
    fn time(&self, budget: LocalBudget) -> Result<Duration> {
        self.asked.borrow_mut().push(budget);
        match self.timings.get(&budget_index(budget)) {
            Some(Ok(elapsed)) => Ok(*elapsed),
            Some(Err(message)) => Err(anyhow!("{message}")),
            None => Err(anyhow!("no timing for {budget:?}")),
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lanes")
        .join(name)
}

fn budget_args(lanes: Vec<PathBuf>, json: bool, out: Option<PathBuf>) -> Args {
    Args {
        check: Vec::new(),
        json,
        out,
        budgets: true,
        lanes,
        runner_minutes: Vec::new(),
    }
}

fn run_budgets(lanes: Vec<PathBuf>, timer: &FakeTimer) -> Result<(Outcome, Vec<Value>)> {
    let mut stdout = Vec::new();
    let outcome = measure(&budget_args(lanes, true, None), timer, &mut stdout)?;
    let rows = String::from_utf8(stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    Ok((outcome, rows))
}

fn row(budget: &str, limit: &str, measured: &str, outcome: &str) -> Value {
    json!({"budget": budget, "limit": limit, "measured": measured, "outcome": outcome})
}

fn fast_row(lanes: Vec<PathBuf>) -> Result<Value> {
    let (_, rows) = run_budgets(lanes, &FakeTimer::passing())?;
    rows.get(4).cloned().context("a fast_lane row")
}

fn gate_row(lanes: Vec<PathBuf>) -> Result<Value> {
    let (_, rows) = run_budgets(lanes, &FakeTimer::passing())?;
    rows.get(5).cloned().context("a gate_lane row")
}

/// The time `seconds` after a fixed synthetic instant.
fn at(seconds: u64) -> String {
    let (minute, second) = (seconds / 60, seconds % 60);
    format!(
        "2026-01-05T{:02}:{:02}:{second:02}Z",
        10 + minute / 60,
        minute % 60
    )
}

fn step(name: &str, conclusion: &str) -> Value {
    json!({
        "completedAt": at(0), "conclusion": conclusion, "name": name,
        "number": 1, "startedAt": at(0), "status": "completed"
    })
}

fn job(name: &str, start: &str, end: &str, steps: Vec<Value>) -> Value {
    json!({
        "completedAt": end, "conclusion": "success", "name": name,
        "startedAt": start, "status": "completed", "steps": steps
    })
}

fn fast_job(wall: u64, cache_step: &str) -> Value {
    job(
        "fast-linux",
        &at(0),
        &at(wall),
        vec![step(cache_step, "success")],
    )
}

/// Writes one run file holding `jobs` and returns its path.
fn run_file(dir: &TempDir, name: &str, jobs: Vec<Value>) -> Result<PathBuf> {
    let path = dir.path().join(name);
    fs::write(&path, serde_json::to_vec(&json!({"jobs": jobs}))?)?;
    Ok(path)
}

fn xtask_perf(args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("perf")
        .args(args)
        .output()
        .context("start the xtask binary")
}

fn runner_minutes(paths: &[PathBuf]) -> Result<String> {
    let mut stdout = Vec::new();
    print_runner_minutes(paths, &mut stdout)?;
    Ok(String::from_utf8(stdout)?)
}

#[test]
fn lane_fast_warm_run_at_280_s_passes() -> Result<()> {
    let row = fast_row(vec![fixture("fast-warm-280.json")])?;
    assert_eq!(
        row,
        self::row("fast_lane", "under 5 min warm", "280.0 s warm", "pass")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_run_at_320_s_fails() -> Result<()> {
    let row = fast_row(vec![fixture("fast-warm-320.json")])?;
    assert_eq!(
        row,
        self::row("fast_lane", "under 5 min warm", "320.0 s warm", "fail")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_run_at_the_300_s_limit_fails_and_one_second_under_passes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let at_limit = run_file(&dir, "300.json", vec![fast_job(300, "cache: warm")])?;
    let under = run_file(&dir, "299.json", vec![fast_job(299, "cache: warm")])?;
    assert_eq!(fast_row(vec![at_limit])?["outcome"], "fail");
    assert_eq!(fast_row(vec![under])?["outcome"], "pass");
    Ok(())
}

#[test]
fn lane_fast_warm_absent_cold_run_is_reported_ungated() -> Result<()> {
    let row = fast_row(vec![fixture("fast-cold.json")])?;
    assert_eq!(
        row,
        self::row("fast_lane", "reported", "610.0 s cold", "pass")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_run_outranks_a_cold_run_and_the_slowest_warm_run_decides() -> Result<()> {
    let row = fast_row(vec![
        fixture("fast-cold.json"),
        fixture("fast-warm-280.json"),
        fixture("fast-warm-320.json"),
    ])?;
    assert_eq!(
        row,
        self::row("fast_lane", "under 5 min warm", "320.0 s warm", "fail")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_or_cold_step_missing_fails_as_no_cache_step() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = run_file(&dir, "run.json", vec![fast_job(100, "Run tests")])?;
    let row = fast_row(vec![path])?;
    assert_eq!(
        row,
        self::row("fast_lane", "under 5 min warm", "no_cache_step", "fail")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_step_skipped_does_not_count_as_warm() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fast = job(
        "fast-linux",
        &at(0),
        &at(100),
        vec![
            step("cache: warm", "skipped"),
            step("cache: cold", "success"),
        ],
    );
    let path = run_file(&dir, "run.json", vec![fast])?;
    assert_eq!(fast_row(vec![path])?["measured"], "100.0 s cold");
    Ok(())
}

#[test]
fn lane_fast_warm_skipped_fast_job_is_not_measured() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut fast = fast_job(0, "cache: warm");
    fast["conclusion"] = json!("skipped");
    let path = run_file(&dir, "run.json", vec![fast])?;
    let row = fast_row(vec![path])?;
    assert_eq!(
        row,
        self::row("fast_lane", "under 5 min warm", "not_measured", "fail")
    );
    Ok(())
}

#[test]
fn lane_fast_warm_unfinished_job_is_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut fast = fast_job(100, "cache: warm");
    fast["status"] = json!("in_progress");
    let path = run_file(&dir, "run.json", vec![fast])?;
    assert!(run_budgets(vec![path], &FakeTimer::passing()).is_err());
    Ok(())
}

#[test]
fn perf_budget_rows_are_the_six_pinned_budgets_with_faked_local_timings() -> Result<()> {
    let timer = FakeTimer::passing();
    let (outcome, rows) = run_budgets(
        vec![fixture("fast-warm-280.json"), fixture("gate.json")],
        &timer,
    )?;
    assert_eq!(
        rows,
        [
            row("check_after_edit", "15 s", "12.0 s", "pass"),
            row("nextest_one_crate", "60 s", "45.0 s", "pass"),
            row("cold_workspace_check", "4 min", "200.0 s", "pass"),
            row("cold_release_build", "10 min", "500.0 s", "pass"),
            row("fast_lane", "under 5 min warm", "280.0 s warm", "pass"),
            // From gate-linux's start, not the earlier start of a job outside
            // the gate set, to gate-suite's completion.
            row("gate_lane", "20 min", "940.0 s", "pass"),
        ]
    );
    assert_eq!(outcome, Outcome::Pass);
    assert_eq!(
        *timer.asked.borrow(),
        [
            LocalBudget::CheckAfterEdit,
            LocalBudget::NextestOneCrate,
            LocalBudget::ColdWorkspaceCheck,
            LocalBudget::ColdReleaseBuild,
        ]
    );
    Ok(())
}

#[test]
fn perf_budget_rows_without_lanes_print_not_measured_and_fail() -> Result<()> {
    let (outcome, rows) = run_budgets(Vec::new(), &FakeTimer::passing())?;
    assert_eq!(rows.len(), 6);
    assert_eq!(
        rows[4],
        row("fast_lane", "under 5 min warm", "not_measured", "fail")
    );
    assert_eq!(rows[5], row("gate_lane", "20 min", "not_measured", "fail"));
    assert_eq!(outcome, Outcome::Fail);
    Ok(())
}

#[test]
fn perf_budget_rows_local_row_passes_at_its_limit_and_fails_past_it() -> Result<()> {
    let timer = FakeTimer::with([
        Ok(Duration::from_secs(15)),
        Ok(Duration::from_millis(60_001)),
        Ok(Duration::from_secs(240)),
        Ok(Duration::from_secs(600)),
    ]);
    let (outcome, rows) = run_budgets(Vec::new(), &timer)?;
    let outcomes: Vec<&Value> = rows.iter().take(4).map(|row| &row["outcome"]).collect();
    assert_eq!(outcomes, ["pass", "fail", "pass", "pass"]);
    assert_eq!(rows[1]["measured"], "60.0 s");
    assert_eq!(outcome, Outcome::Fail);
    Ok(())
}

#[test]
fn perf_budget_rows_gate_lane_fails_at_20_min_and_passes_one_second_under() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gate_run = |name: &str, wall: u64| {
        run_file(
            &dir,
            name,
            vec![
                job("gate-linux", &at(0), &at(wall - 10), Vec::new()),
                job("gate-suite", &at(wall - 5), &at(wall), Vec::new()),
            ],
        )
    };
    let at_limit = gate_row(vec![gate_run("1200.json", 1_200)?])?;
    assert_eq!(at_limit, row("gate_lane", "20 min", "1200.0 s", "fail"));
    let under = gate_row(vec![gate_run("1199.json", 1_199)?])?;
    assert_eq!(under, row("gate_lane", "20 min", "1199.0 s", "pass"));
    Ok(())
}

#[test]
fn perf_budget_rows_gate_lane_without_a_gate_job_is_not_measured() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = run_file(
        &dir,
        "run.json",
        vec![job("gate-suite", &at(0), &at(5), Vec::new())],
    )?;
    assert_eq!(gate_row(vec![path])?["measured"], "not_measured");
    Ok(())
}

#[test]
fn perf_budget_rows_timer_error_fails_only_its_row() -> Result<()> {
    let timer = FakeTimer::with([
        Ok(Duration::from_secs(1)),
        Ok(Duration::from_secs(1)),
        Err("cargo check exited with 101".to_owned()),
        Ok(Duration::from_secs(1)),
    ]);
    let (outcome, rows) = run_budgets(Vec::new(), &timer)?;
    assert_eq!(rows.len(), 6);
    assert_eq!(
        rows[2],
        row("cold_workspace_check", "4 min", "command_error", "fail")
    );
    assert_eq!(rows[3]["outcome"], "pass");
    assert_eq!(outcome, Outcome::Fail);
    Ok(())
}

#[test]
fn perf_budget_rows_refuse_an_unknown_field_before_any_timing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut fast = fast_job(100, "cache: warm");
    fast["runnerName"] = json!("synthetic");
    let path = run_file(&dir, "run.json", vec![fast])?;
    let timer = FakeTimer::passing();
    let error = run_budgets(vec![path], &timer)
        .err()
        .context("an unknown field is refused")?;
    assert!(
        error
            .root_cause()
            .downcast_ref::<serde_json::Error>()
            .is_some()
    );
    assert!(timer.asked.borrow().is_empty());
    Ok(())
}

#[test]
fn perf_budget_rows_refuse_a_malformed_timestamp() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (index, bad) in [
        "2026-02-29T00:00:00Z",
        "2026-01-05 10:00:00Z",
        "2026-01-05T10:00:00+00:00",
        "2026-01-05T24:00:00Z",
        "2026-13-01T00:00:00Z",
        "",
    ]
    .into_iter()
    .enumerate()
    {
        let path = run_file(
            &dir,
            &format!("{index}.json"),
            vec![job("scan", bad, &at(1), Vec::new())],
        )?;
        let error = run_budgets(vec![path], &FakeTimer::passing())
            .err()
            .with_context(|| format!("{bad:?} is refused"))?;
        assert!(
            error
                .root_cause()
                .downcast_ref::<serde_json::Error>()
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn perf_budget_rows_refuse_a_missing_run_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let error = run_budgets(vec![dir.path().join("absent.json")], &FakeTimer::passing())
        .err()
        .context("a missing file is refused")?;
    let io_error = error
        .root_cause()
        .downcast_ref::<io::Error>()
        .context("an io error")?;
    assert_eq!(io_error.kind(), io::ErrorKind::NotFound);
    Ok(())
}

#[test]
fn perf_budget_rows_text_table_prints_one_line_per_budget() -> Result<()> {
    let mut stdout = Vec::new();
    measure(
        &budget_args(vec![fixture("fast-cold.json")], false, None),
        &FakeTimer::passing(),
        &mut stdout,
    )?;
    let text = String::from_utf8(stdout)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6);
    assert_eq!(
        lines[0],
        "check_after_edit      pass  12.0 s  (limit: 15 s)"
    );
    assert_eq!(
        lines[4],
        "fast_lane             pass  610.0 s cold  (limit: reported)"
    );
    assert_eq!(
        lines[5],
        "gate_lane             fail  not_measured  (limit: 20 min)"
    );
    Ok(())
}

#[test]
fn perf_budget_rows_out_file_holds_the_json_rows_and_stdout_ends_with_its_digest() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("nested/budgets.jsonl");
    let mut stdout = Vec::new();
    measure(
        &budget_args(Vec::new(), true, Some(out.clone())),
        &FakeTimer::passing(),
        &mut stdout,
    )?;
    let written = fs::read(&out)?;
    let stdout = String::from_utf8(stdout)?;
    let (rows, digest) = stdout
        .trim_end()
        .rsplit_once('\n')
        .context("rows, then the digest line")?;
    assert_eq!(format!("{rows}\n").as_bytes(), written.as_slice());
    let hex: String = Sha256::digest(&written)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(digest, format!("sha256:{hex}"));
    Ok(())
}

#[test]
fn perf_budget_rows_lanes_without_budgets_is_a_usage_error() -> Result<()> {
    let lanes = fixture("gate.json");
    let output = xtask_perf(&["--lanes", lanes.to_str().context("a UTF-8 path")?])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn runner_minutes_sum_over_fixture_runs_equals_the_hand_computed_figure() -> Result<()> {
    // fast-warm-280: scan 40 + fast-linux 280 + fast-windows 180 + ci-ok 5 = 505 s;
    // gate: plan 20 + 720 + 840 + 930 + skipped 0 + 5 + 5 = 2520 s;
    // 3025 s / 60 = 50.41... min.
    let text = runner_minutes(&[fixture("fast-warm-280.json"), fixture("gate.json")])?;
    assert_eq!(text, "runner time: 3025 s, 50.4 min\n");
    Ok(())
}

#[test]
fn runner_minutes_sum_from_the_command_line_matches() -> Result<()> {
    let fast = fixture("fast-warm-280.json");
    let gate = fixture("gate.json");
    let output = xtask_perf(&[
        "--runner-minutes",
        fast.to_str().context("a UTF-8 path")?,
        gate.to_str().context("a UTF-8 path")?,
    ])?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "runner time: 3025 s, 50.4 min\n"
    );
    Ok(())
}

#[test]
fn runner_minutes_sum_of_a_run_with_no_jobs_is_zero() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = run_file(&dir, "empty.json", Vec::new())?;
    assert_eq!(runner_minutes(&[path])?, "runner time: 0 s, 0.0 min\n");
    Ok(())
}

#[test]
fn runner_minutes_sum_counts_across_midnight_year_end_and_a_leap_day() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = run_file(
        &dir,
        "run.json",
        vec![
            job(
                "a",
                "2027-12-31T23:59:59Z",
                "2028-01-01T00:00:01Z",
                Vec::new(),
            ),
            job(
                "b",
                "2028-02-28T23:59:30Z",
                "2028-02-29T00:00:58Z",
                Vec::new(),
            ),
            job(
                "c",
                "2028-02-29T23:59:00Z",
                "2028-03-01T00:00:00Z",
                Vec::new(),
            ),
        ],
    )?;
    // 2 + 88 + 60 = 150 s = 2.5 min.
    assert_eq!(runner_minutes(&[path])?, "runner time: 150 s, 2.5 min\n");
    Ok(())
}

#[test]
fn runner_minutes_sum_refuses_a_job_that_ends_before_it_starts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = run_file(
        &dir,
        "run.json",
        vec![job("a", &at(10), &at(5), Vec::new())],
    )?;
    assert!(runner_minutes(&[path]).is_err());
    Ok(())
}

#[test]
fn runner_minutes_sum_refuses_an_unfinished_job() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut unfinished = job("a", &at(0), "0001-01-01T00:00:00Z", Vec::new());
    unfinished["status"] = json!("in_progress");
    let path = run_file(&dir, "run.json", vec![unfinished])?;
    assert!(runner_minutes(&[path]).is_err());
    Ok(())
}

#[test]
fn runner_minutes_sum_with_check_is_a_usage_error() -> Result<()> {
    let gate = fixture("gate.json");
    let output = xtask_perf(&[
        "--runner-minutes",
        gate.to_str().context("a UTF-8 path")?,
        "--check",
        "1",
    ])?;
    assert_eq!(output.status.code(), Some(2));
    Ok(())
}
