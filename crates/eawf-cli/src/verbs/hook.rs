//! `eawf hook`: serve installed hook entries and acknowledge hook health rows.
//!
//! The hook health files belong to the `eawf-hook` binary, which every
//! install ships beside `eawf`; these verbs run it.

use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};

use clap::{Args, Subcommand};
use eawf_layout::{Class, process};
use eawf_model::error::ExitCode as Exit;
use serde_json::json;

use super::{DEV5, Invocation, not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf hook`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Serve a hook entry installed by an eawf 0.7 plugin.
    Run(Run),
    /// Dispatch a hook event to the hub.
    Dispatch,
    /// Acknowledge hook health rows.
    #[command(subcommand)]
    Health(HealthCommand),
}

/// Arguments of `eawf hook run`.
#[derive(Debug, Args)]
pub struct Run {
    /// The hook event.
    #[arg(value_name = "EVENT")]
    pub event: String,

    /// Trailing arguments of the installed entry, accepted and ignored.
    #[arg(
        value_name = "ARG",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    #[expect(dead_code, reason = "accepted and ignored, as 0.7 entries pass them")]
    pub args: Vec<String>,
}

/// The verbs of `eawf hook health`.
#[derive(Debug, Subcommand)]
pub enum HealthCommand {
    /// Acknowledge the hook health rows.
    Ack,
}

/// Runs `eawf hook` and its verbs.
///
/// # Errors
///
/// Returns the usage error of `hook dispatch`, which this build does not
/// hold, and the failures of [`ack`].
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Run(run) => {
            stand_down(&run.event);
            Ok(())
        }
        Command::Health(HealthCommand::Ack) => ack(invocation),
        Command::Dispatch => Err(not_built(invocation, DEV5).into()),
    }
}

/// Passes the event of an eawf 0.7 plugin entry to `eawf-hook`, which
/// records the stale plugin and stands down. A hook never fails its host,
/// so nothing that goes wrong here changes the exit status.
fn stand_down(event: &str) {
    if let Ok(hook) = hook_binary() {
        // The host reads only the hook's own output.
        let _ = process::command(hook).args(["legacy-run", event]).status();
    }
}

/// Acknowledges the hook failures of the managed repository found from
/// `EAWF_ROOT`, `-w` or the working directory, and prints how many it
/// cleared.
///
/// # Errors
///
/// Returns a usage error when no managed repository is found, a defect
/// when the working directory cannot be read, when `eawf-hook` cannot be
/// started or prints no count, and the exit status of one that exits
/// non-zero.
fn ack(invocation: &Invocation) -> Result<(), Failure> {
    let home = hub_call::repo_home(invocation)?;
    let managed = hub_call::discover(invocation)
        .map_err(|error| error.to_string())
        .and_then(|repo| {
            (repo.class == Class::Managed)
                .then_some(repo)
                .ok_or_else(|| "the repository is not in the eawf 0.1 layout".to_owned())
        });
    let repo = match managed {
        Ok(repo) => repo,
        Err(reason) => {
            return Err(UsageError {
                message: format!("no managed repository here: {reason}"),
                entity_ref: Some(home.display().to_string()),
                remediation: "run eawf hook health ack inside a repository eawf manages".to_owned(),
            }
            .into());
        }
    };
    let hook = hook_binary()?;
    // eawf-hook finds the repository from its working directory.
    let output = process::command(&hook)
        .arg("health-ack")
        .current_dir(&repo.main_root)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| cannot_run(&hook, &error))?;
    exit_of(output.status)?;
    let count: u32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|error| Failure::Defect(format!("eawf-hook printed no count: {error}")))?;
    if invocation.json {
        return print_envelope(&invocation.verb, json!({ "acknowledged": count }));
    }
    print_text(&format!("acknowledged {count} hook failures\n"));
    Ok(())
}

/// Runs `eawf-hook` with `args` and the streams of this process.
///
/// # Errors
///
/// Returns a defect when `eawf-hook` cannot be started, and the exit
/// status of one that exits non-zero.
pub fn run_hook(args: &[&str]) -> Result<(), Failure> {
    let hook = hook_binary()?;
    let status = process::command(&hook)
        .args(args)
        .status()
        .map_err(|error| cannot_run(&hook, &error))?;
    exit_of(status)
}

/// The `eawf-hook` binary in the folder of the running `eawf`.
///
/// # Errors
///
/// Returns a defect when the running binary cannot be located.
fn hook_binary() -> Result<PathBuf, Failure> {
    let eawf = std::env::current_exe()
        .map_err(|error| Failure::Defect(format!("cannot locate the eawf binary: {error}")))?;
    Ok(eawf.with_file_name(format!("eawf-hook{}", std::env::consts::EXE_SUFFIX)))
}

fn cannot_run(hook: &std::path::Path, error: &std::io::Error) -> Failure {
    Failure::Defect(format!("cannot run {}: {error}", hook.display()))
}

/// `Ok` for a zero exit status; else the status as an eawf exit status,
/// a signal or an unknown number exiting `INTERNAL_ERROR`.
fn exit_of(status: ExitStatus) -> Result<(), Failure> {
    match status.code() {
        Some(0) => Ok(()),
        code => Err(Failure::Exit(
            code.and_then(|code| u8::try_from(code).ok())
                .and_then(|code| Exit::try_from(code).ok())
                .unwrap_or(Exit::InternalError),
        )),
    }
}
