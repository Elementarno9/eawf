//! `eawf batch`: create, show, list, edit, squash, rebind and integrate Batches.

use clap::{Args, Subcommand};
use eawf_model::entity_read::EntityGroup;
use eawf_model::status::EntityRef;

use super::{DEV4, Invocation, not_built};
use crate::hub_call::{self, Retry};
use crate::usage::Failure;

/// The verbs of `eawf batch`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Batch.
    Create,
    /// Print one Batch.
    Show(Show),
    /// List the Batches.
    List,
    /// Move a Batch to another status.
    Edit(Edit),
    /// Squash a Batch's Task commits into one commit.
    Squash,
    /// Rebind a Batch's recorded commits to its squashed commit.
    Rebind,
    /// Rebind recorded commits through a history-rewrite commit map.
    RebindRewritten,
    /// Land a Batch on its target branch.
    Integrate,
    /// Close the Batches whose commits have landed.
    CloseLanded,
}

/// Arguments of `eawf batch show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Batch's key.
    #[arg(value_name = "BAT")]
    pub batch: String,
}

/// Arguments of `eawf batch edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The Batch's key.
    #[arg(value_name = "BAT")]
    pub batch: String,

    /// The status to move to.
    #[arg(long, value_name = "STATUS")]
    pub to: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// The projection route the Batch reads use.
const ROUTE: &str = "batch.detail";

/// Runs `eawf batch` and its verbs: `show` and `list` read the
/// `batch.detail` route, `edit` sends a transition.
///
/// # Errors
///
/// Returns the usage error of a malformed key or status, the failures of
/// the hub call, and the usage error of a verb whose handler this build
/// does not hold, naming the release planned to build it.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Batch;
    match command {
        Command::Show(args) => hub_call::route(invocation, ROUTE, Some(args.batch), "batch"),
        Command::List => hub_call::route(invocation, ROUTE, None, "batch"),
        Command::Edit(args) => hub_call::transition(
            invocation,
            group,
            EntityRef::Batch(hub_call::key(&args.batch, group)?),
            &args.to,
            args.retry,
        ),
        Command::Create
        | Command::Squash
        | Command::Rebind
        | Command::RebindRewritten
        | Command::Integrate
        | Command::CloseLanded => Err(not_built(invocation, DEV4).into()),
    }
}
