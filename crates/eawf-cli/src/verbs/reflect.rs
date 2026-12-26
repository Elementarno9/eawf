//! `eawf reflect`: run, show, export and prune reflect reports, and manage prices.

use clap::Subcommand;

use super::{DEV6, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf reflect`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a reflect job and print its progress.
    Run,
    /// Print the reflect report.
    Show,
    /// Export the reflect report.
    Export,
    /// Prune old reflect reports.
    Prune,
    /// Check and refresh the cached model prices.
    #[command(subcommand)]
    Prices(PricesCommand),
}

/// The verbs of `eawf reflect prices`.
#[derive(Debug, Subcommand)]
pub enum PricesCommand {
    /// Check the cached prices against the vendor page.
    Check,
    /// Refresh the cached prices.
    Refresh,
}

/// Runs `eawf reflect` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV6).into())
}
