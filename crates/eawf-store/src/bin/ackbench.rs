//! Measures the acknowledgement latency of the group-commit writer at a
//! fixed open-loop rate.
//!
//! Usage: `ackbench <data dir> <rate> <secs> <window ms> <max group>`.
//!
//! The bench opens a fresh store in `<data dir>`, submits `rate * secs`
//! `state` records on a fixed schedule of `rate` per second, waits for
//! every answer, verifies the whole chain, removes `<data dir>` and prints
//! one JSON line; the run itself is [`eawf_store::bench::run`].
//!
//! The writer groups at most 256 messages within 5 ms and takes no other
//! values, so `<window ms>` and `<max group>` must be 5 and 256; they are
//! still arguments, so a recorded command line states the configuration.
//!
//! Exit status: 0 when every record was acknowledged after its sync and
//! the chain verifies; 1 when a record was refused, failed or acknowledged
//! early, the chain is broken, or the bench itself failed; 2 for a bad
//! argument or a data folder that exists and is not empty, which is left
//! untouched. The data folder is removed on every path that created it.
//!
//! Test only: `EAWF_ACKBENCH_FAULT_SYNC_AFTER=<n>` fails every sync after
//! the first `n` groups, so a test can prove the folder is removed when a
//! run fails midway.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use eawf_store::bench::{self, Config, DataDir, FAULT_VAR, WRITER_GROUP_MAX, WRITER_WINDOW_MS};

const USAGE: &str = "usage: ackbench <data dir> <rate> <secs> <window ms> <max group>";

/// The parsed command line.
struct Args {
    dir: PathBuf,
    config: Config,
}

impl Args {
    /// Parses the five positional arguments and the fault variable.
    ///
    /// # Errors
    ///
    /// Returns the message for a missing, extra or unparsable argument, a
    /// zero rate or duration, a total over `u64`, or a window or group
    /// size the writer does not use.
    fn parse(args: &[OsString], fault: Option<OsString>) -> Result<Self, String> {
        let [dir, rate, secs, window_ms, max_group] = args else {
            return Err(format!("expected 5 arguments, got {}", args.len()));
        };
        let rate = positive("rate", rate)?;
        let secs = positive("secs", secs)?;
        if rate.checked_mul(secs).is_none() {
            return Err(format!("rate {rate} times secs {secs} is too large"));
        }
        let window_ms = positive("window ms", window_ms)?;
        let max_group = positive("max group", max_group)?;
        if window_ms != WRITER_WINDOW_MS || max_group != WRITER_GROUP_MAX {
            return Err(format!(
                "the writer groups at most {WRITER_GROUP_MAX} messages within \
                 {WRITER_WINDOW_MS} ms and takes no other values"
            ));
        }
        Ok(Self {
            dir: PathBuf::from(dir),
            config: Config {
                rate,
                secs,
                fault_after: bench::fault_after(fault)?,
            },
        })
    }
}

/// Parses `value` as a whole number above zero named `name`.
fn positive(name: &str, value: &OsString) -> Result<u64, String> {
    value
        .to_str()
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| format!("{name} must be a whole number above zero"))
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args = match Args::parse(&argv, std::env::var_os(FAULT_VAR)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("ackbench: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let dir = match DataDir::claim(&args.dir) {
        Ok(Some(dir)) => dir,
        Ok(None) => {
            eprintln!(
                "ackbench: {} exists and is not an empty folder; it is left untouched",
                args.dir.display()
            );
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("ackbench: {}: {error}", args.dir.display());
            return ExitCode::FAILURE;
        }
    };
    let outcome = bench::run(&args.dir, &args.config);
    let removed = dir.remove();
    let mut code = ExitCode::SUCCESS;
    match outcome {
        Ok(outcome) => {
            if !outcome.passed() {
                code = ExitCode::FAILURE;
            }
            println!("{}", outcome.json(&args.config));
        }
        Err(message) => {
            eprintln!("ackbench: {message}");
            code = ExitCode::FAILURE;
        }
    }
    if let Err(error) = removed {
        eprintln!("ackbench: remove {}: {error}", args.dir.display());
        code = ExitCode::FAILURE;
    }
    code
}
