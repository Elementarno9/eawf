//! `eawf status`: print the repository's status.

use std::io::{self, Write};

use eawf_cli::decode::Answer;
use eawf_model::protocol::StatusParams;

use super::Invocation;
use crate::hub_call::{self, Hub};
use crate::usage::Failure;

/// Arguments of `eawf status`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf status`: sends `daemon.status` with the main checkout of
/// the repository the command runs in, so every linked worktree reports
/// the repository's one status.
///
/// # Errors
///
/// Returns the failures of the repository lookup and of the hub call.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let repo = hub_call::repository(invocation)?;
    let params = StatusParams {
        cwd: Some(repo.main_root),
    };
    Hub::connect(invocation)?.finish("daemon.status", &params, text)
}

/// Renders the hub's identity, then the repository's active Milestone and
/// open Tasks.
fn text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Status(status) = answer else {
        return writeln!(out, "{}", serde_json::to_string(answer).unwrap_or_default());
    };
    writeln!(
        out,
        "hub: eawfd {} (pid {}, protocol {})",
        status.version, status.pid, status.protocol_version
    )?;
    if let Some(native) = &status.native {
        writeln!(
            out,
            "milestone: {}",
            native.active_milestone.as_deref().unwrap_or("none active")
        )?;
        writeln!(out, "open tasks: {}", native.open_task_count)?;
        for task in &native.open_tasks {
            writeln!(out, "  {task}")?;
        }
    }
    Ok(())
}
