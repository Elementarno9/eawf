//! `eawf export`: export the local log to a file.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use std::path::PathBuf;

use super::{DEV6, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf export`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Export every repository of the instance.
    #[arg(long)]
    pub all: bool,

    /// The file to write.
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
}

/// Runs `eawf export`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV6).into())
}
