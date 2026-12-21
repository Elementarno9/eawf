//! `eawf sync`: render the repository's agent and host files.

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf sync`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf sync`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
