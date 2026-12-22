//! `eawf skill`: list skills and check skill reports.

use clap::Subcommand;

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf skill`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the skills.
    List,
    /// Check an agent report against its skill's schema.
    CheckReport,
}

/// Runs `eawf skill` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
