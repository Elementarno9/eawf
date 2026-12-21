//! `eawf setup`: set up this machine for eawf.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf setup`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Remove what setup installed.
    #[arg(long)]
    pub uninstall: bool,
}

/// Runs `eawf setup`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
