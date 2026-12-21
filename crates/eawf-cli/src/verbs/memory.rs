//! `eawf memory`: list, show, change, review and import memory notes.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use clap::{Args, Subcommand};

use super::{DEV4, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf memory`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the memory notes.
    List,
    /// Print one memory note.
    Show(Show),
    /// Add a memory note.
    Add,
    /// Change a memory note.
    Edit(Edit),
    /// Retire a memory note.
    Retire(Retire),
    /// Review the captured memory notes.
    Review,
    /// Import the host's memory files.
    Import,
}

/// Arguments of `eawf memory show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The note's id.
    #[arg(value_name = "NOTE")]
    pub note: String,
}

/// Arguments of `eawf memory edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The note's id.
    #[arg(value_name = "NOTE")]
    pub note: String,
}

/// Arguments of `eawf memory retire`.
#[derive(Debug, Args)]
pub struct Retire {
    /// The note's id.
    #[arg(value_name = "NOTE")]
    pub note: String,
}

/// Runs `eawf memory` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV4).into())
}
