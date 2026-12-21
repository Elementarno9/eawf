//! `eawf runtime`: certify the installed runtime harnesses.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use clap::{Args, Subcommand};

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf runtime`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Probe the installed runtime and record its certification or quarantine.
    Certify(Certify),
}

/// Arguments of `eawf runtime certify`.
#[derive(Debug, Args)]
pub struct Certify {
    /// The runtime to probe, such as claude-code or codex.
    #[arg(value_name = "RUNTIME")]
    pub runtime: String,

    /// Walk the containment canary as a Run under this Task; needs --actor.
    #[arg(long, value_name = "TASK", requires = "actor")]
    pub task: Option<String>,

    /// The principal the canary Run is recorded against.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: Option<String>,

    /// The lowest version the certification covers; needs --max-version.
    #[arg(long, value_name = "VERSION", requires = "max_version")]
    pub min_version: Option<String>,

    /// The highest version the certification covers; needs --min-version.
    #[arg(long, value_name = "VERSION", requires = "min_version")]
    pub max_version: Option<String>,
}

/// Runs `eawf runtime` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
