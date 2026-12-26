//! `eawf repository`: create repository records.

use clap::Subcommand;

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf repository`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a repository record.
    Create,
}

/// Runs `eawf repository` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
