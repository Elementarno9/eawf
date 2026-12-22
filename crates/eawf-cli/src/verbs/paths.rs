//! `eawf paths`: print the machine-local paths.

use clap::Subcommand;

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf paths`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the machine-local paths of this repository.
    Local,
}

/// Runs `eawf paths` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
