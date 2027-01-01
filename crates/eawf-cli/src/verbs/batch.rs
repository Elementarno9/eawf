//! `eawf batch`: create, show, list, edit, squash, rebind and integrate Batches.

use clap::{Args, Subcommand};
use eawf_model::domain::BatchCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::BatchKey;
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV7, Invocation, not_built};
use crate::hub_call::{self, Retry};
use crate::usage::Failure;

/// The verbs of `eawf batch`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Batch in a PLANNED or ACTIVE Milestone.
    Create(Create),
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

/// Arguments of `eawf batch create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The new Batch's key.
    #[arg(value_name = "BAT")]
    pub batch: String,

    /// The Milestone the Batch belongs to.
    #[arg(long, value_name = "MLS")]
    pub milestone: String,

    /// What the Batch delivers, at most 72 characters.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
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
/// `batch.detail` route, `create` sends `domain.batch.create`, `edit` sends a
/// transition.
///
/// # Errors
///
/// Returns the usage error of a malformed key or status, the failures of
/// the hub call, and the usage error of a verb whose handler this build
/// does not hold, naming the release planned to build it.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Batch;
    match command {
        Command::Create(args) => {
            let key: BatchKey = hub_call::key(&args.batch, group)?;
            let doc = BatchCreateDoc {
                key: key.clone(),
                milestone: hub_call::key(&args.milestone, EntityGroup::Milestone)?,
                title: args.title,
            };
            hub_call::create(
                invocation,
                "domain.batch.create",
                EntityKey::Batch(key),
                args.actor,
                &doc,
                args.retry,
            )
        }
        Command::Show(args) => hub_call::route(invocation, ROUTE, Some(args.batch), "batch"),
        Command::List => hub_call::route(invocation, ROUTE, None, "batch"),
        Command::Edit(args) => hub_call::transition(
            invocation,
            group,
            EntityRef::Batch(hub_call::key(&args.batch, group)?),
            &args.to,
            args.retry,
        ),
        Command::Squash
        | Command::Rebind
        | Command::RebindRewritten
        | Command::Integrate
        | Command::CloseLanded => Err(not_built(invocation, DEV7).into()),
    }
}
