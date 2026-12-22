//! `eawf ui`: open the console.

use super::{DEV6, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf ui`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf ui`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV6).into())
}
