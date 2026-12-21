//! `cargo xtask perf`: measures the performance checks and the build-time budgets.
//!
//! Check N is measured by the workspace binary `perf-c<N>`: it is built
//! with `cargo build --release --locked --bin perf-c<N> --bin eawf --bin
//! eawfd --bin eawf-hook`, so a probe can drive the shipped binaries from
//! the release folder named by `EAWF_PERF_BIN_DIR`, and run with `--json`
//! in a temporary home, and prints one [`Row`] on standard output.

pub mod budgets;
mod checks;
pub mod lanes;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitCode, Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};

use checks::CHECKS;
pub use checks::{Outcome, ProbeOutput, Row};

/// Arguments of `cargo xtask perf`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Measure only this check; repeat for several. Without it every check runs.
    #[arg(long = "check", value_name = "N", value_parser = parse_check)]
    pub check: Vec<u8>,
    /// Print one JSON row per check instead of the text table.
    #[arg(long)]
    pub json: bool,
    /// Also write the JSON rows to this file and print its digest as the last line.
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,
    /// Measure the six build-time budget rows instead of the checks.
    #[arg(long, conflicts_with = "check")]
    pub budgets: bool,
    /// A `gh run view <id> --json jobs` file the lane budget rows read;
    /// repeat for several. Without one both lane rows fail as not measured.
    #[arg(long, value_name = "FILE", requires = "budgets")]
    pub lanes: Vec<PathBuf>,
    /// Sum the runner time of every job of these `gh run view <id> --json
    /// jobs` files instead of measuring.
    #[arg(
        long = "runner-minutes",
        value_name = "FILE",
        num_args = 1..,
        conflicts_with_all = ["check", "budgets", "out"]
    )]
    pub runner_minutes: Vec<PathBuf>,
}

/// Measures one check and reports what its probe gave.
pub trait Probe {
    /// Runs the probe of check `check`.
    ///
    /// # Arguments
    ///
    /// * `check` - one of the check numbers `cargo xtask perf` accepts.
    ///
    /// # Returns
    ///
    /// The probe's standard output, or why there is none.
    fn measure(&self, check: u8) -> ProbeOutput;
}

/// Runs `cargo xtask perf` against the probe binaries of this workspace.
///
/// # Returns
///
/// Exit status 0 when every selected check or budget passes, or the runner
/// time is printed, and 1 when one fails or an input cannot be read; clap
/// exits 2 on a usage error before this runs.
pub fn run(args: Args) -> ExitCode {
    let stdout = &mut io::stdout().lock();
    let result = if !args.runner_minutes.is_empty() {
        lanes::print_runner_minutes(&args.runner_minutes, stdout).map(|()| Outcome::Pass)
    } else if args.budgets {
        CargoProbe::load().and_then(|probe| {
            let timer = budgets::CargoTimer {
                cargo: probe.cargo,
                root: probe.root,
                target: probe.target,
            };
            budgets::measure(&args, &timer, stdout)
        })
    } else {
        CargoProbe::load().and_then(|probe| measure(&args, &probe, stdout))
    };
    match result {
        Ok(outcome) => ExitCode::from(outcome.exit_status()),
        Err(error) => {
            eprintln!("perf: {error:#}");
            ExitCode::from(Outcome::Fail.exit_status())
        }
    }
}

/// Measures the selected checks and prints one row per check.
///
/// # Arguments
///
/// * `args` - the parsed command line; an empty `check` list selects every
///   check, and rows keep the order of the check table whatever the order
///   or repetition of `check`.
/// * `probe` - measures each selected check.
/// * `stdout` - receives the rows, then `sha256:<64 hex>` of the `out` file
///   as the last line when `args.out` is set.
///
/// # Returns
///
/// [`Outcome::Pass`] when every selected check passes, else
/// [`Outcome::Fail`].
///
/// # Errors
///
/// Returns an error when a row cannot be serialized, the `out` file or its
/// parent folder cannot be written, or `stdout` refuses a write.
pub fn measure(args: &Args, probe: &dyn Probe, stdout: &mut dyn Write) -> Result<Outcome> {
    let rows: Vec<Row> = CHECKS
        .iter()
        .filter(|check| args.check.is_empty() || args.check.contains(&check.number))
        .map(|check| check.row(probe.measure(check.number)))
        .collect();

    let mut lines = String::new();
    for row in &rows {
        lines.push_str(&serde_json::to_string(row).context("serialize a perf row")?);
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
                "check {:>2}  {outcome}  {}  (threshold: {})",
                row.check, row.measured, row.threshold
            )?;
        }
    }
    if let Some(out) = &args.out {
        write_out(out, lines.as_bytes())?;
        writeln!(stdout, "sha256:{}", hex_sha256(lines.as_bytes()))?;
    }

    let passed = rows.iter().all(|row| row.outcome == Outcome::Pass);
    Ok(if passed { Outcome::Pass } else { Outcome::Fail })
}

/// Accepts only the numbers of the measured checks, so an unknown check is
/// a usage error rather than a failing row.
fn parse_check(value: &str) -> Result<u8, String> {
    let known: Vec<String> = CHECKS
        .iter()
        .map(|check| check.number.to_string())
        .collect();
    value
        .parse::<u8>()
        .ok()
        .filter(|number| CHECKS.iter().any(|check| check.number == *number))
        .ok_or_else(|| format!("not a perf check; choose one of {}", known.join(", ")))
}

fn write_out(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::write(path, contents).with_context(|| format!("write {}", path.display()))
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The per-user roots a probe resolves its config, state, cache and socket
/// folders from; each points into the temporary home, so a probe never
/// touches the machine's own instance.
const XDG_ROOTS: [&str; 4] = [
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
];

/// The shipped binaries built with every probe, so a probe runs the
/// binaries users get rather than a copy of their code.
const SHIPPED_BINS: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];

/// The variable that names the release folder holding the probe and the
/// shipped binaries.
const BIN_DIR_VAR: &str = "EAWF_PERF_BIN_DIR";

/// The probe binaries of this workspace, built and run through cargo.
struct CargoProbe {
    cargo: OsString,
    root: PathBuf,
    target: PathBuf,
    bins: BTreeSet<String>,
}

impl CargoProbe {
    /// Lists the workspace's binaries and target folder once, so a check
    /// with no probe binary costs no build.
    fn load() -> Result<Self> {
        // `cargo xtask` runs under `cargo run`, which names its own cargo.
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .context("the xtask crate sits two levels below the workspace root")?
            .to_owned();
        let output = Command::new(&cargo)
            .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
            .current_dir(&root)
            .stderr(Stdio::inherit())
            .output()
            .context("start cargo metadata")?;
        ensure!(
            output.status.success(),
            "cargo metadata exited with {}",
            output.status
        );
        let metadata: Value =
            serde_json::from_slice(&output.stdout).context("parse cargo metadata")?;
        let target = metadata
            .get("target_directory")
            .and_then(Value::as_str)
            .context("cargo metadata names the target directory")?
            .into();
        let bins = metadata
            .get("packages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|package| package.get("targets").and_then(Value::as_array))
            .flatten()
            .filter(|target| {
                target
                    .get("kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
            })
            .filter_map(|target| target.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        Ok(Self {
            cargo,
            root,
            target,
            bins,
        })
    }

    /// The one `cargo build` of the probe `bin` and the shipped binaries;
    /// its output goes to standard error, which keeps standard output for
    /// the rows alone.
    fn build_command(&self, bin: &str) -> Command {
        let mut command = Command::new(&self.cargo);
        command.args(["build", "--release", "--locked", "--bin", bin]);
        for shipped in SHIPPED_BINS {
            command.args(["--bin", shipped]);
        }
        command.current_dir(&self.root).stdout(io::stderr());
        command
    }

    /// The run of the built probe `bin` in the temporary `home`, with every
    /// per-user root inside it and the release folder in [`BIN_DIR_VAR`].
    fn probe_command(&self, bin: &str, home: &Path) -> Command {
        let release = self.target.join("release");
        let mut command =
            Command::new(release.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX)));
        command
            .arg("--json")
            .env("HOME", home)
            .envs(XDG_ROOTS.map(|root| (root, home.join(root))))
            .env(BIN_DIR_VAR, &release)
            .current_dir(home)
            .stderr(Stdio::inherit());
        command
    }

    /// The probe binary of check `check`, `None` when the workspace has none.
    fn probe_bin(&self, check: u8) -> Option<String> {
        let bin = format!("perf-c{check}");
        self.bins.contains(&bin).then_some(bin)
    }

    fn build_and_run(&self, bin: &str) -> Result<String> {
        let status = self
            .build_command(bin)
            .status()
            .context("start cargo build")?;
        ensure!(status.success(), "cargo build exited with {status}");

        let home = std::env::temp_dir().join(format!("xtask-perf-{bin}-{}", process::id()));
        fs::create_dir(&home).with_context(|| format!("create {}", home.display()))?;
        for root in XDG_ROOTS {
            let path = home.join(root);
            fs::create_dir(&path).with_context(|| format!("create {}", path.display()))?;
        }
        let output = self.probe_command(bin, &home).output();
        if let Err(error) = fs::remove_dir_all(&home) {
            eprintln!("perf: remove {}: {error}", home.display());
        }
        let output = output.with_context(|| format!("start {bin}"))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl Probe for CargoProbe {
    fn measure(&self, check: u8) -> ProbeOutput {
        let Some(bin) = self.probe_bin(check) else {
            return ProbeOutput::NotBuilt;
        };
        match self.build_and_run(&bin) {
            Ok(stdout) => ProbeOutput::Printed(stdout),
            Err(error) => {
                eprintln!("perf: {bin}: {error:#}");
                ProbeOutput::Failed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;
    use std::process::Command;

    use super::{BIN_DIR_VAR, CargoProbe, XDG_ROOTS};

    fn args(command: &Command) -> Vec<&OsStr> {
        command.get_args().collect()
    }

    fn env<'a>(command: &'a Command, name: &str) -> Option<&'a OsStr> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value)
    }

    #[test]
    fn perf_checks_workspace_lists_perf_c5_and_the_shipped_binaries() -> anyhow::Result<()> {
        let probe = CargoProbe::load()?;
        for bin in ["perf-c5", "eawf", "eawfd", "eawf-hook"] {
            assert!(probe.bins.contains(bin), "{bin} in {:?}", probe.bins);
        }
        assert_eq!(probe.probe_bin(5).as_deref(), Some("perf-c5"));
        assert_eq!(probe.probe_bin(4).as_deref(), Some("perf-c4"));
        Ok(())
    }

    #[test]
    fn perf_checks_probe_build_is_one_cargo_build_of_the_probe_and_the_shipped_binaries()
    -> anyhow::Result<()> {
        let probe = CargoProbe::load()?;
        let command = probe.build_command("perf-c5");
        assert_eq!(command.get_program(), probe.cargo.as_os_str());
        assert_eq!(
            args(&command),
            [
                "build",
                "--release",
                "--locked",
                "--bin",
                "perf-c5",
                "--bin",
                "eawf",
                "--bin",
                "eawfd",
                "--bin",
                "eawf-hook"
            ]
        );
        assert_eq!(command.get_current_dir(), Some(probe.root.as_path()));
        Ok(())
    }

    #[test]
    fn perf_checks_probe_runs_with_the_release_folder_as_bin_dir() -> anyhow::Result<()> {
        let probe = CargoProbe::load()?;
        let home = Path::new("perf-home");
        let command = probe.probe_command("perf-c5", home);
        let release = probe.target.join("release");
        assert_eq!(
            Path::new(command.get_program()),
            release.join(format!("perf-c5{}", std::env::consts::EXE_SUFFIX))
        );
        assert_eq!(args(&command), ["--json"]);
        assert_eq!(env(&command, BIN_DIR_VAR), Some(release.as_os_str()));
        assert_eq!(env(&command, "HOME"), Some(home.as_os_str()));
        for root in XDG_ROOTS {
            assert_eq!(
                env(&command, root).map(Path::new),
                Some(home.join(root).as_path())
            );
        }
        assert_eq!(command.get_current_dir(), Some(home));
        Ok(())
    }
}
