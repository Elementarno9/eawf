//! `eawf decision`: show and list Decisions.

use clap::{Args, Subcommand};
use eawf_model::entity_read::EntityGroup;

use super::Invocation;
use crate::hub_call;
use crate::usage::Failure;

/// The verbs of `eawf decision`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print one Decision.
    Show(Show),
    /// List the Decisions.
    List,
}

/// Arguments of `eawf decision show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Decision's key.
    #[arg(value_name = "DECISION")]
    pub decision: String,
}

/// Runs `eawf decision` and its verbs through `entity.show` and `entity.list`.
///
/// # Errors
///
/// Returns the failures of the hub call.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Show(args) => hub_call::show(invocation, EntityGroup::Decision, args.decision),
        Command::List => hub_call::list(invocation, EntityGroup::Decision),
    }
}
