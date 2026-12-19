//! The build-time budgets `cargo xtask perf --budgets` measures: four rows
//! timed by cargo commands on this machine and two lane rows read from the
//! job lists of CI runs.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::lanes::{self, FastLane};
use super::{Args, Outcome};

/// A budget timed by running a cargo command on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalBudget {
    /// `cargo check -p <crate>` after a one-file edit, 4 jobs.
    CheckAfterEdit,
    /// `cargo nextest run -p <crate>` after a one-file edit.
    NextestOneCrate,
    /// `cargo check` of every workspace target with no build cache.
    ColdWorkspaceCheck,
    /// `cargo build --release` of every binary with no build cache.
    ColdReleaseBuild,
}

/// Times the command of a local budget.
pub trait Timer {
    /// Runs the command of `budget` and times it.
    ///
    /// # Arguments
    ///
    /// * `budget` - the budget whose command runs.
    ///
    /// # Returns
    ///
    /// The wall time of the timed command.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot start or fails.
    fn time(&self, budget: LocalBudget) -> Result<Duration>;
}

/// A local budget with its printed name and limit. A local row passes at
/// or under its cap: the spec replaces a budget by any measured value that
/// does not exceed it.
struct Local {
    budget: LocalBudget,
    name: &'static str,
    limit: &'static str,
    cap: Duration,
}

/// The local budgets, in the order the rows are printed.
const LOCAL: [Local; 4] = [
    Local {
        budget: LocalBudget::CheckAfterEdit,
        name: "check_after_edit",
        limit: "15 s",
        cap: Duration::from_secs(15),
    },
    Local {
        budget: LocalBudget::NextestOneCrate,
        name: "nextest_one_crate",
        limit: "60 s",
        cap: Duration::from_secs(60),
    },
    Local {
        budget: LocalBudget::ColdWorkspaceCheck,
        name: "cold_workspace_check",
        limit: "4 min",
        cap: Duration::from_secs(240),
    },
    Local {
        budget: LocalBudget::ColdReleaseBuild,
        name: "cold_release_build",
        limit: "10 min",
        cap: Duration::from_secs(600),
    },
];

const FAST_LANE: &str = "fast_lane";
const FAST_LANE_LIMIT: &str = "under 5 min warm";
/// The limit of a fast-lane row measured on a cold cache, which is
/// reported and never gated.
const REPORTED: &str = "reported";
/// The lane budgets are "under" their value, so a run at the value fails.
const FAST_LANE_CAP: Duration = Duration::from_secs(300);

const GATE_LANE: &str = "gate_lane";
const GATE_LANE_LIMIT: &str = "20 min";
const GATE_LANE_CAP: Duration = Duration::from_secs(1_200);

/// The `measured` value of a lane row with no run to read.
const NOT_MEASURED: &str = "not_measured";
/// The `measured` value of a fast-lane row whose jobs ran no cache step,
/// so warm and cold cannot be told apart.
const NO_CACHE_STEP: &str = "no_cache_step";
/// The `measured` value of a local row whose command failed.
const COMMAND_ERROR: &str = "command_error";

/// One printed line of `cargo xtask perf --budgets`.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct BudgetRow {
    budget: &'static str,
    limit: &'static str,
    measured: String,
    outcome: Outcome,
}

/// Measures the build-time budgets and prints one row per budget: the four
/// local rows, then `fast_lane` and `gate_lane`.
///
/// # Arguments
///
/// * `args` - the parsed command line; `lanes` names the run files the
///   lane rows read, and with none both lane rows fail as `not_measured`.
/// * `timer` - times the command of each local budget.
/// * `stdout` - receives the rows, then `sha256:<64 hex>` of the `out` file
///   as the last line when `args.out` is set.
///
/// # Returns
///
/// [`Outcome::Pass`] when every row passes, else [`Outcome::Fail`].
///
/// # Errors
///
/// Returns an error when a run file cannot be read or parsed, a lane job
/// it names has not completed, a row cannot be serialized, the `out` file
/// cannot be written, or `stdout` refuses a write.
pub fn measure(args: &Args, timer: &dyn Timer, stdout: &mut dyn Write) -> Result<Outcome> {
    // Read the run files first, so a bad one fails before the long builds.
    let runs = lanes::read(&args.lanes)?;
    let fast = lanes::fast_lane(&runs)?;
    let gate = lanes::gate_lane(&runs)?;

    let mut rows: Vec<BudgetRow> = LOCAL
        .iter()
        .map(|local| local.row(timer.time(local.budget)))
        .collect();
    rows.push(fast_lane_row(fast));
    rows.push(gate_lane_row(gate));

    let mut lines = String::new();
    for row in &rows {
        lines.push_str(&serde_json::to_string(row).context("serialize a budget row")?);
        lines.push('\n');
    }
    if args.json {
        stdout.write_all(lines.as_bytes())?;
    } else {
        for row in &rows {
            let outcome = match row.outcome {
                Outcome::Pass => "pass",
                Outcome::Fail => "fail",
            };
            writeln!(
                stdout,
                "{:<20}  {outcome}  {}  (limit: {})",
                row.budget, row.measured, row.limit
            )?;
        }
    }
    if let Some(out) = &args.out {
        super::write_out(out, lines.as_bytes())?;
        writeln!(stdout, "sha256:{}", super::hex_sha256(lines.as_bytes()))?;
    }

    let passed = rows.iter().all(|row| row.outcome == Outcome::Pass);
    Ok(if passed { Outcome::Pass } else { Outcome::Fail })
}

impl Local {
    fn row(&self, timed: Result<Duration>) -> BudgetRow {
        let (measured, outcome) = match timed {
            Ok(elapsed) => (seconds(elapsed), pass_if(elapsed <= self.cap)),
            Err(error) => {
                eprintln!("perf: {}: {error:#}", self.name);
                (COMMAND_ERROR.to_owned(), Outcome::Fail)
            }
        };
        BudgetRow {
            budget: self.name,
            limit: self.limit,
            measured,
            outcome,
        }
    }
}

fn fast_lane_row(fast: FastLane) -> BudgetRow {
    let (limit, measured, outcome) = match fast {
        FastLane::Warm(wall) => (
            FAST_LANE_LIMIT,
            format!("{} warm", seconds(wall)),
            pass_if(wall < FAST_LANE_CAP),
        ),
        FastLane::Cold(wall) => (REPORTED, format!("{} cold", seconds(wall)), Outcome::Pass),
        FastLane::NoCacheStep => (FAST_LANE_LIMIT, NO_CACHE_STEP.to_owned(), Outcome::Fail),
        FastLane::NotMeasured => (FAST_LANE_LIMIT, NOT_MEASURED.to_owned(), Outcome::Fail),
    };
    BudgetRow {
        budget: FAST_LANE,
        limit,
        measured,
        outcome,
    }
}

fn gate_lane_row(gate: Option<Duration>) -> BudgetRow {
    let (measured, outcome) = match gate {
        Some(wall) => (seconds(wall), pass_if(wall < GATE_LANE_CAP)),
        None => (NOT_MEASURED.to_owned(), Outcome::Fail),
    };
    BudgetRow {
        budget: GATE_LANE,
        limit: GATE_LANE_LIMIT,
        measured,
        outcome,
    }
}

fn pass_if(met: bool) -> Outcome {
    if met { Outcome::Pass } else { Outcome::Fail }
}

fn seconds(duration: Duration) -> String {
    format!("{:.1} s", duration.as_secs_f64())
}

/// The crate the one-crate budgets edit, check and test.
const ONE_CRATE: &str = "eawf-model";
/// The file of [`ONE_CRATE`] the one-file edit touches, from the workspace
/// root.
const EDITED_FILE: &str = "crates/eawf-model/src/lib.rs";
/// The build jobs of every timed command, as the budgets are set for.
const JOBS: &str = "4";

/// Times the local budgets by running cargo in this workspace.
pub(super) struct CargoTimer {
    /// The cargo binary to run.
    pub(super) cargo: OsString,
    /// The workspace root.
    pub(super) root: PathBuf,
    /// The workspace's target folder; the cold builds use a fresh folder
    /// inside it.
    pub(super) target: PathBuf,
}

impl Timer for CargoTimer {
    fn time(&self, budget: LocalBudget) -> Result<Duration> {
        match budget {
            LocalBudget::CheckAfterEdit => {
                let check = ["check", "--locked", "--package", ONE_CRATE, "--jobs", JOBS];
                // Untimed, so the timed run compiles the edited crate alone.
                self.cargo(&check, None)?;
                self.touch_edited_file()?;
                timed(|| self.cargo(&check, None))
            }
            LocalBudget::NextestOneCrate => {
                self.touch_edited_file()?;
                timed(|| {
                    self.cargo(
                        &[
                            "nextest",
                            "run",
                            "--locked",
                            "--package",
                            ONE_CRATE,
                            "--build-jobs",
                            JOBS,
                        ],
                        None,
                    )
                })
            }
            LocalBudget::ColdWorkspaceCheck => self.cold(&[
                "check",
                "--locked",
                "--workspace",
                "--all-targets",
                "--jobs",
                JOBS,
            ]),
            LocalBudget::ColdReleaseBuild => {
                self.cold(&["build", "--locked", "--release", "--bins", "--jobs", JOBS])
            }
        }
    }
}

impl CargoTimer {
    /// Runs cargo in the workspace root, its output on standard error so
    /// standard output keeps the rows alone.
    fn cargo(&self, args: &[&str], target: Option<&Path>) -> Result<()> {
        let mut command = Command::new(&self.cargo);
        command
            .args(args)
            .current_dir(&self.root)
            .stdout(io::stderr());
        if let Some(target) = target {
            // An empty wrapper overrides a configured one, so no compiler
            // cache serves the cold build.
            command
                .env("CARGO_TARGET_DIR", target)
                .env("RUSTC_WRAPPER", "");
        }
        let status = command.status().context("start cargo")?;
        ensure!(
            status.success(),
            "cargo {} exited with {status}",
            args.join(" ")
        );
        Ok(())
    }

    /// Marks the edited file as changed by moving its modification time to
    /// now; cargo then recompiles its crate as after an edit, and the
    /// working tree stays unchanged.
    fn touch_edited_file(&self) -> Result<()> {
        let path = self.root.join(EDITED_FILE);
        File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .with_context(|| format!("touch {}", path.display()))
    }

    /// Times one cargo command in a fresh target folder, removed after.
    fn cold(&self, args: &[&str]) -> Result<Duration> {
        let target = self.target.join("perf-cold");
        remove_if_present(&target)?;
        let elapsed = timed(|| self.cargo(args, Some(target.as_path())));
        remove_if_present(&target)?;
        elapsed
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", path.display()))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

fn timed(command: impl FnOnce() -> Result<()>) -> Result<Duration> {
    let start = Instant::now();
    command()?;
    Ok(start.elapsed())
}
