//! `eawf mcp`: serve the eawf_ask tool over stdio.

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf mcp`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf mcp`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
