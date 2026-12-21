//! `eawf local`: reap and tidy machine-local files.

use clap::Subcommand;

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf local`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Reap the machine-local files past their retention.
    Gc,
    /// Move stray machine-local files into their folders.
    Tidy,
}

/// Runs `eawf local` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
