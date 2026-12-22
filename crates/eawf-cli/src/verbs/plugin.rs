//! `eawf plugin`: install, check, package and sync the host plugins.

use clap::Subcommand;

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf plugin`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install the eawf plugin into a host.
    Install,
    /// Check the installed plugins.
    Doctor,
    /// Package the plugins for release.
    Package,
    /// Render the plugin files of this repository.
    Sync,
}

/// Runs `eawf plugin` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
