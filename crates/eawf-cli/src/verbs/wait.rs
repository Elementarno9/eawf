//! `eawf wait`: wait until a job, question set or Run is done, or until anything needs attention.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// Arguments of `eawf wait`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The job, question set or Run to wait for.
    #[arg(value_name = "JOB, QSET or RUN")]
    pub key: Option<String>,

    /// Wait until the key is done, or until anything needs attention.
    #[arg(long, value_name = "EVENT", value_parser = ["done", "attention"])]
    pub until: Option<String>,

    /// Give up after this many seconds.
    #[arg(long, value_name = "seconds")]
    pub timeout: Option<String>,
}

/// Runs `eawf wait`.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
