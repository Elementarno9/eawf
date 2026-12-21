//! `eawf track`: create, show, list and edit Tracks.

use clap::{Args, Subcommand};
use eawf_model::domain::{EditFields, EditTarget, TrackCreateDoc};
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::TrackKey;
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV4, Invocation, VERSION};
use crate::hub_call::{self, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf track`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Track.
    Create(Create),
    /// Print one Track.
    Show(Show),
    /// List the Tracks.
    List,
    /// Rename a Track, change its policy or retire it.
    Edit(Edit),
}

/// Arguments of `eawf track create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The new Track's key.
    #[arg(value_name = "KEY")]
    pub track: String,

    /// The Track's name.
    #[arg(long, value_name = "text")]
    pub name: String,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf track show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Track's key.
    #[arg(value_name = "KEY")]
    pub track: String,
}

/// Arguments of `eawf track edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The Track's key.
    #[arg(value_name = "KEY")]
    pub track: String,

    /// The Track's new name.
    #[arg(long, value_name = "text")]
    pub name: Option<String>,

    /// The Track's new policy.
    #[arg(long, value_name = "value")]
    pub policy: Option<String>,

    /// Retire the Track.
    #[arg(long, value_name = "STATUS", value_parser = ["RETIRED"])]
    pub to: Option<String>,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// The projection route the Track reads use.
const ROUTE: &str = "track";

/// Runs `eawf track` and its verbs: `show` and `list` read the `track`
/// route, `edit --name` sends `domain.edit` and `edit --to RETIRED` a
/// transition.
///
/// # Errors
///
/// Returns the usage error of a malformed key or flag set, the failures
/// of the hub call, and the usage error of `edit --policy`, which this
/// build does not hold.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Track;
    match command {
        Command::Create(args) => {
            let key: TrackKey = hub_call::key(&args.track, group)?;
            let doc = TrackCreateDoc {
                key: key.clone(),
                name: args.name,
            };
            hub_call::create(
                invocation,
                "domain.track.create",
                EntityKey::Track(key),
                args.actor,
                &doc,
                args.retry,
            )
        }
        Command::Show(args) => hub_call::route(invocation, ROUTE, Some(args.track), "track"),
        Command::List => hub_call::route(invocation, ROUTE, None, "track"),
        Command::Edit(args) => edit(args, invocation),
    }
}

/// Runs `eawf track edit`: one change per command.
fn edit(args: Edit, invocation: &Invocation) -> Result<(), Failure> {
    let key: TrackKey = hub_call::key(&args.track, EntityGroup::Track)?;
    match (args.name, args.policy, args.to) {
        (_, Some(_), _) => Err(UsageError {
            message: "eawf track edit --policy has no handler in this build".to_owned(),
            entity_ref: Some("--policy".to_owned()),
            remediation: format!("not built in {VERSION}; planned for {DEV4}"),
        }
        .into()),
        (Some(name), None, None) => hub_call::edit(
            invocation,
            EditTarget::Track(key),
            EditFields {
                title: None,
                description: None,
                name: Some(name),
            },
            args.retry,
        ),
        (None, None, Some(to)) => hub_call::transition(
            invocation,
            EntityGroup::Track,
            EntityRef::Track(key),
            &to,
            args.retry,
        ),
        (Some(_), None, Some(_)) => Err(UsageError {
            message: "--to moves the status and takes no field".to_owned(),
            entity_ref: Some("--to".to_owned()),
            remediation: "rename and retire the Track in two commands".to_owned(),
        }
        .into()),
        (None, None, None) => Err(UsageError {
            message: format!("eawf {} needs a change", invocation.verb),
            entity_ref: Some(args.track),
            remediation: "pass --name <text> or --to RETIRED".to_owned(),
        }
        .into()),
    }
}
