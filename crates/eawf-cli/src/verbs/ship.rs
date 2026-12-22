//! `eawf ship`: open, check and accept a Milestone pull request.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use clap::{Args, Subcommand};

use super::{DEV6, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf ship`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open the pull request of a Milestone.
    Open(Open),
    /// Run the ship checks on this branch.
    Check(Check),
    /// Accept a Milestone pull request.
    Accept,
}

/// Arguments of `eawf ship open`.
#[derive(Debug, Args)]
pub struct Open {
    /// The Milestone's key.
    #[arg(value_name = "MLS")]
    pub milestone: String,
}

/// Arguments of `eawf ship check`.
#[derive(Debug, Args)]
pub struct Check {
    /// The integration branch to compare with, such as origin/dev.
    #[arg(long, value_name = "BRANCH")]
    pub base: Option<String>,
}

/// Runs `eawf ship` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV6).into())
}
