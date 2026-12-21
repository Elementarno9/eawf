//! `eawf git`: commit, cherry-pick and push through eawf's checks.

use clap::Subcommand;

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf git`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Commit with eawf's checks.
    Commit,
    /// Cherry-pick with eawf's checks.
    CherryPick,
    /// Push with eawf's checks.
    Push,
}

/// Runs `eawf git` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
