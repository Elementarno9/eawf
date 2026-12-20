//! The probe of perf check 5: acknowledgement p99 of the group-commit
//! writer in each of three runs at 1,000 writes per second for 10 s.
//!
//! Usage: `perf-c5 --json`, as `cargo xtask perf` runs it in a temporary
//! home. The runs use fresh stores in `$HOME/perf-c5`, which is removed
//! afterwards, and the probe prints exactly one JSON row; the measurement
//! is [`eawf_store::bench::check_5_runs`].
//!
//! Exit status: 0 when the row passes, 1 when it fails, 2 for any other
//! argument, an unset `HOME` or a bad fault variable, with no row printed.
//!
//! Test only: `EAWF_ACKBENCH_FAULT_SYNC_AFTER=<n>` fails every sync after
//! the first `n` groups of each run.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use eawf_store::bench::{self, CHECK_5_SECS, FAULT_VAR, RowOutcome};

const USAGE: &str = "usage: perf-c5 --json";

fn main() -> ExitCode {
    let argv: Vec<OsString> = env::args_os().skip(1).collect();
    if argv != ["--json"] {
        eprintln!("perf-c5: {USAGE}");
        return ExitCode::from(2);
    }
    let fault_after = match bench::fault_after(env::var_os(FAULT_VAR)) {
        Ok(fault_after) => fault_after,
        Err(message) => {
            eprintln!("perf-c5: {message}");
            return ExitCode::from(2);
        }
    };
    let Some(home) = env::var_os("HOME") else {
        eprintln!("perf-c5: HOME is not set");
        return ExitCode::from(2);
    };
    let runs = bench::check_5_runs(
        &PathBuf::from(home).join("perf-c5"),
        CHECK_5_SECS,
        fault_after,
    );
    let row = bench::check_5_row(&runs);
    match serde_json::to_string(&row) {
        Ok(line) => println!("{line}"),
        Err(error) => {
            eprintln!("perf-c5: serialize the row: {error}");
            return ExitCode::FAILURE;
        }
    }
    match row.outcome {
        RowOutcome::Pass => ExitCode::SUCCESS,
        RowOutcome::Fail => ExitCode::FAILURE,
    }
}
