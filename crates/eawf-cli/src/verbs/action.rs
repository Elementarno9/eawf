//! `eawf action`: show and list actions.

use clap::{Args, Subcommand};
use eawf_model::entity_read::EntityGroup;

use super::Invocation;
use crate::hub_call;
use crate::usage::Failure;

/// The verbs of `eawf action`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print one action.
    Show(Show),
    /// List the actions.
    List,
}

/// Arguments of `eawf action show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The action's key.
    #[arg(value_name = "ACT")]
    pub action: String,
}

/// Runs `eawf action` and its verbs through `entity.show` and `entity.list`.
///
/// # Errors
///
/// Returns the failures of the hub call.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Show(args) => hub_call::show(invocation, EntityGroup::Action, args.action),
        Command::List => hub_call::list(invocation, EntityGroup::Action),
    }
}
