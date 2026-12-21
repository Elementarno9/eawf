//! `eawf dispatch`: ask for the next Task to dispatch.

use clap::Subcommand;

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf dispatch`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the next Task to dispatch.
    Next,
}

/// Runs `eawf dispatch` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
