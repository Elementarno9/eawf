//! `eawf research`: check research briefs.

use clap::Subcommand;

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf research`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check a research brief against its schema.
    Check,
}

/// Runs `eawf research` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
