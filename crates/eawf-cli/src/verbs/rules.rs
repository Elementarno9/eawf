//! `eawf rules`: list, show, change and check rules.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use clap::{Args, Subcommand};

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf rules`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the rules.
    List,
    /// Print one rule.
    Show(Show),
    /// Add a rule.
    Add,
    /// Change a rule.
    Edit(Edit),
    /// Disable a rule.
    Disable(Disable),
    /// Enable a disabled rule.
    Enable(Enable),
    /// Remove a rule.
    Remove(Remove),
    /// Check the rules.
    Check,
    /// Print how the rendered rules differ from the committed ones.
    Diff,
}

/// Arguments of `eawf rules show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The rule's id.
    #[arg(value_name = "id")]
    pub id: String,
}

/// Arguments of `eawf rules edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The rule's id.
    #[arg(value_name = "id")]
    pub id: String,
}

/// Arguments of `eawf rules disable`.
#[derive(Debug, Args)]
pub struct Disable {
    /// The rule's id.
    #[arg(value_name = "id")]
    pub id: String,
}

/// Arguments of `eawf rules enable`.
#[derive(Debug, Args)]
pub struct Enable {
    /// The rule's id.
    #[arg(value_name = "id")]
    pub id: String,

    /// Enable it in the user layer only.
    #[arg(long)]
    pub user: bool,
}

/// Arguments of `eawf rules remove`.
#[derive(Debug, Args)]
pub struct Remove {
    /// The rule's id.
    #[arg(value_name = "id")]
    pub id: String,
}

/// Runs `eawf rules` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
