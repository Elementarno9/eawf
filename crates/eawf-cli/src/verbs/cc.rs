//! `eawf cc`: render the Claude Code status line.

use clap::Subcommand;

use super::Invocation;
use super::hook::run_hook;
use crate::usage::Failure;

/// The verbs of `eawf cc`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Render the Claude Code status line from the payload on standard input.
    Statusline,
}

/// Runs `eawf cc statusline`: the `eawf-hook` binary beside `eawf` renders
/// the status line from the same standard input, so both entry points
/// print the same rows.
///
/// # Errors
///
/// Returns a defect when `eawf-hook` cannot be started, and the exit
/// status of one that exits non-zero.
pub fn handle(command: Command, _invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Statusline => run_hook(&["statusline"]),
    }
}
