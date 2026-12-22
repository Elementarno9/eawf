//! `eawf milestone`: create, show, list, edit and purge Milestones.

#![expect(
    dead_code,
    reason = "the purge handler that reads its argument is not built yet"
)]

use clap::{Args, Subcommand};
use eawf_model::domain::{EditFields, EditTarget, MilestoneCreateDoc};
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::{MilestoneKey, TrackKey};
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV5, Invocation, not_built};
use crate::hub_call::{self, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf milestone`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Milestone.
    Create(Create),
    /// Print one Milestone.
    Show(Show),
    /// List the Milestones.
    List,
    /// Change a Milestone's fields or move it to another status.
    Edit(Edit),
    /// Purge a Milestone that holds no started work.
    Purge(Purge),
}

/// Arguments of `eawf milestone create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The new Milestone's key.
    #[arg(value_name = "MLS")]
    pub milestone: String,

    /// The Track the Milestone belongs to.
    #[arg(long, value_name = "KEY")]
    pub track: String,

    /// The Milestone's title.
    #[arg(long, value_name = "text")]
    pub title: String,

    /// The Milestone's long-form purpose.
    #[arg(long, value_name = "text")]
    pub description: Option<String>,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf milestone show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Milestone's key.
    #[arg(value_name = "MLS")]
    pub milestone: String,
}

/// Arguments of `eawf milestone edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The Milestone's key.
    #[arg(value_name = "MLS")]
    pub milestone: String,

    /// The status to move to.
    #[arg(long, value_name = "STATUS")]
    pub to: Option<String>,

    /// The Milestone's new title.
    #[arg(long, value_name = "text")]
    pub title: Option<String>,

    /// The Milestone's new long-form purpose.
    #[arg(long, value_name = "text")]
    pub description: Option<String>,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf milestone purge`.
#[derive(Debug, Args)]
pub struct Purge {
    /// The Milestone's key.
    #[arg(value_name = "MLS")]
    pub milestone: String,
}

/// Runs `eawf milestone` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a malformed key or flag set, the failures
/// of the hub call, and the usage error of `purge`, which this build does
/// not hold.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Milestone;
    match command {
        Command::Create(args) => {
            let key: MilestoneKey = hub_call::key(&args.milestone, group)?;
            let doc = MilestoneCreateDoc {
                key: key.clone(),
                track: hub_call::key::<TrackKey>(&args.track, EntityGroup::Track)?,
                title: args.title,
                description: args.description.unwrap_or_default(),
            };
            hub_call::create(
                invocation,
                "domain.milestone.create",
                EntityKey::Milestone(key),
                args.actor,
                &doc,
                args.retry,
            )
        }
        Command::Show(args) => hub_call::show(invocation, group, args.milestone),
        Command::List => hub_call::list(invocation, group),
        Command::Edit(args) => edit(args, invocation),
        Command::Purge(_) => Err(not_built(invocation, DEV5).into()),
    }
}

/// Runs `eawf milestone edit`: `--to` alone sends a transition, the
/// fields alone send `domain.edit`.
fn edit(args: Edit, invocation: &Invocation) -> Result<(), Failure> {
    let key: MilestoneKey = hub_call::key(&args.milestone, EntityGroup::Milestone)?;
    let fields = args.title.is_some() || args.description.is_some();
    match args.to {
        Some(to) if !fields => hub_call::transition(
            invocation,
            EntityGroup::Milestone,
            EntityRef::Milestone(key),
            &to,
            args.retry,
        ),
        Some(_) => Err(UsageError {
            message: "--to moves the status and takes no field".to_owned(),
            entity_ref: Some("--to".to_owned()),
            remediation: "run the status move and the field change as two commands".to_owned(),
        }
        .into()),
        None if !fields => Err(UsageError {
            message: format!("eawf {} needs a change", invocation.verb),
            entity_ref: Some(args.milestone),
            remediation: "pass --to <STATUS>, --title <text> or --description <text>".to_owned(),
        }
        .into()),
        None => hub_call::edit(
            invocation,
            EditTarget::Milestone(key),
            EditFields {
                title: args.title,
                description: args.description,
                name: None,
            },
            args.retry,
        ),
    }
}
