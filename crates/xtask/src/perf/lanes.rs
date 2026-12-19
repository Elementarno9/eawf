//! The CI lane timings `cargo xtask perf` reads from the job lists that
//! `gh run view <id> --json jobs` exports, one run per file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::de::{self, IgnoredAny};
use serde::{Deserialize, Deserializer};

/// The fast-lane job, whose wall time is the fast-lane budget.
const FAST_JOB: &str = "fast-linux";

/// The steps the fast-lane job runs on a cache hit and on a cache miss;
/// the one that ran tells a warm run from a cold one.
const WARM_STEP: &str = "cache: warm";
const COLD_STEP: &str = "cache: cold";

/// The jobs `gate-suite` aggregates; the earliest start among those that
/// ran opens the gate-lane wall time.
const GATE_JOBS: [&str; 4] = ["gate-linux", "gate-macos", "gate-windows", "windows-jail"];

/// The aggregate gate job, whose completion closes the gate-lane wall time.
const GATE_SUITE: &str = "gate-suite";

/// The conclusion GitHub gives a job or step whose `if` condition was false.
const SKIPPED: &str = "skipped";

/// One run's job list.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    jobs: Vec<Job>,
}

/// One job of a run. Every field `gh` exports is named, so a renamed or
/// added field is refused rather than silently misread.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Job {
    name: String,
    status: String,
    conclusion: String,
    started_at: Timestamp,
    completed_at: Timestamp,
    steps: Vec<Step>,
    // Optional so a synthetic fixture can leave out the run's identity.
    #[serde(rename = "databaseId")]
    _database_id: Option<IgnoredAny>,
    #[serde(rename = "url")]
    _url: Option<IgnoredAny>,
}

/// One step of a job.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Step {
    name: String,
    conclusion: String,
    #[serde(rename = "status")]
    _status: IgnoredAny,
    #[serde(rename = "number")]
    _number: IgnoredAny,
    #[serde(rename = "startedAt")]
    _started_at: IgnoredAny,
    #[serde(rename = "completedAt")]
    _completed_at: IgnoredAny,
}

/// A UTC instant in whole seconds since the Unix epoch, read from the
/// `YYYY-MM-DDTHH:MM:SSZ` form GitHub prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Timestamp(i64);

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_timestamp(&text)
            .map(Self)
            .ok_or_else(|| de::Error::custom(format!("not a YYYY-MM-DDTHH:MM:SSZ time: {text}")))
    }
}

fn parse_timestamp(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let separators = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'Z'),
    ];
    if bytes.len() != 20 || separators.iter().any(|&(at, byte)| bytes[at] != byte) {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<i64> {
        let digits = text.get(from..to)?;
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    let in_range = (1..=12).contains(&month)
        && (1..=month_days).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    in_range
        .then(|| days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days from 1970-01-01 to a proleptic Gregorian date, by the era
/// decomposition of Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

impl Job {
    /// The job's wall time from start to completion.
    ///
    /// # Errors
    ///
    /// Returns an error when the job has not completed or completed before
    /// it started.
    fn wall_time(&self) -> Result<Duration> {
        ensure!(
            self.status == "completed",
            "job {} has status {}, not completed",
            self.name,
            self.status
        );
        let seconds = self.completed_at.0 - self.started_at.0;
        let seconds = u64::try_from(seconds)
            .with_context(|| format!("job {} completed before it started", self.name))?;
        Ok(Duration::from_secs(seconds))
    }

    fn ran(&self) -> bool {
        self.conclusion != SKIPPED
    }

    fn ran_step(&self, name: &str) -> bool {
        self.steps.iter().any(|step| {
            step.name == name && !step.conclusion.is_empty() && step.conclusion != SKIPPED
        })
    }
}

/// Reads the job lists of the given run files.
///
/// # Arguments
///
/// * `paths` - files holding the output of `gh run view <id> --json jobs`.
///
/// # Returns
///
/// One [`Run`] per file, in the order given.
///
/// # Errors
///
/// Returns an error naming the file when one cannot be read or is not a
/// job list of that shape.
pub(super) fn read(paths: &[PathBuf]) -> Result<Vec<Run>> {
    paths.iter().map(|path| read_one(path)).collect()
}

fn read_one(path: &Path) -> Result<Run> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

/// What the fast-lane jobs of the given runs measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FastLane {
    /// No run has a fast-lane job that ran.
    NotMeasured,
    /// Fast-lane jobs ran, but none ran a cache step.
    NoCacheStep,
    /// The slowest fast-lane job that ran on a warm cache.
    Warm(Duration),
    /// The slowest fast-lane job that ran on a cold cache, when none ran
    /// warm.
    Cold(Duration),
}

/// Measures the fast lane over the given runs.
///
/// Warm runs take precedence because only they are held to the budget; the
/// slowest warm run is the one that decides it.
///
/// # Errors
///
/// Returns an error when a fast-lane job that ran has not completed.
pub(super) fn fast_lane(runs: &[Run]) -> Result<FastLane> {
    let jobs: Vec<&Job> = runs
        .iter()
        .flat_map(|run| &run.jobs)
        .filter(|job| job.name == FAST_JOB && job.ran())
        .collect();
    let slowest = |step: &str| -> Result<Option<Duration>> {
        let mut slowest = None;
        for job in jobs.iter().filter(|job| job.ran_step(step)) {
            slowest = slowest.max(Some(job.wall_time()?));
        }
        Ok(slowest)
    };
    Ok(match (slowest(WARM_STEP)?, slowest(COLD_STEP)?) {
        (Some(warm), _) => FastLane::Warm(warm),
        (None, Some(cold)) => FastLane::Cold(cold),
        (None, None) if jobs.is_empty() => FastLane::NotMeasured,
        (None, None) => FastLane::NoCacheStep,
    })
}

/// Measures the gate lane over the given runs: per run, the wall time from
/// the earliest start of a gate job that ran to the completion of
/// `gate-suite`.
///
/// # Returns
///
/// The slowest such wall time, or `None` when no run has a completed
/// `gate-suite` job with a gate job that ran.
///
/// # Errors
///
/// Returns an error when a run's `gate-suite` job has not completed or
/// completed before its first gate job started.
pub(super) fn gate_lane(runs: &[Run]) -> Result<Option<Duration>> {
    let mut slowest = None;
    for run in runs {
        let Some(suite) = run.jobs.iter().find(|job| job.name == GATE_SUITE) else {
            continue;
        };
        let first_start = run
            .jobs
            .iter()
            .filter(|job| GATE_JOBS.contains(&job.name.as_str()) && job.ran())
            .map(|job| job.started_at)
            .min();
        let Some(first_start) = first_start else {
            continue;
        };
        ensure!(
            suite.status == "completed",
            "job {GATE_SUITE} has status {}, not completed",
            suite.status
        );
        let seconds = u64::try_from(suite.completed_at.0 - first_start.0)
            .context("gate-suite completed before its first gate job started")?;
        slowest = slowest.max(Some(Duration::from_secs(seconds)));
    }
    Ok(slowest)
}

/// Sums the runner time of every job of the given run files and prints it
/// as one line `runner time: <seconds> s, <minutes> min`, minutes to one
/// decimal.
///
/// # Arguments
///
/// * `paths` - files holding the output of `gh run view <id> --json jobs`.
/// * `stdout` - receives the line.
///
/// # Errors
///
/// Returns an error when a file cannot be read or parsed, a job has not
/// completed or completed before it started, or `stdout` refuses a write.
pub fn print_runner_minutes(paths: &[PathBuf], stdout: &mut dyn Write) -> Result<()> {
    let mut total = Duration::ZERO;
    for run in read(paths)? {
        for job in &run.jobs {
            total += job.wall_time()?;
        }
    }
    let seconds = total.as_secs();
    writeln!(
        stdout,
        "runner time: {seconds} s, {:.1} min",
        total.as_secs_f64() / 60.0
    )?;
    Ok(())
}
