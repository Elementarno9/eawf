//! `eawf task`: create, show, list, edit and prove Tasks.

use clap::{Args, Subcommand};
use eawf_model::domain::TaskCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::TaskKey;
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV5, Invocation, not_built, word_not_built};
use crate::hub_call::{self, Retry};
use crate::usage::Failure;

/// The verbs of `eawf task`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Task.
    Create(Create),
    /// Print one Task with its criteria and evidence.
    Show(Show),
    /// List the Tasks.
    List(List),
    /// Move a Task to another status.
    Edit(Edit),
    /// Run a Task's gates and record the result.
    Prove,
}

/// Arguments of `eawf task list`.
#[derive(Debug, Args)]
pub struct List {
    /// List only the Tasks in this status.
    #[arg(long, value_name = "status")]
    pub status: Option<String>,
}

/// Arguments of `eawf task create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The new Task's key.
    #[arg(value_name = "TASK")]
    pub task: String,

    /// The Task's title.
    #[arg(long, value_name = "text")]
    pub title: String,

    /// Why the Task exists.
    #[arg(long, value_name = "text")]
    pub intent: String,

    /// The Task kind; the default kind when absent.
    #[arg(long, value_name = "text")]
    pub kind: Option<String>,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf task show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Task's key.
    #[arg(value_name = "TASK")]
    pub task: String,
}

/// Arguments of `eawf task edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The Task's key.
    #[arg(value_name = "TASK")]
    pub task: String,

    /// The status to move to.
    #[arg(long, value_name = "STATUS")]
    pub to: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf task` and its verbs. A created Task has no criteria and no
/// write claims; a plan gives them.
///
/// # Errors
///
/// Returns the usage error of a malformed key or status, the failures of
/// the hub call, and the usage error of `prove`, which this build does
/// not hold.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Task;
    match command {
        Command::Create(args) => {
            let key: TaskKey = hub_call::key(&args.task, group)?;
            let doc = TaskCreateDoc {
                key: key.clone(),
                title: args.title,
                kind: args.kind,
                intent: args.intent,
                criteria: Vec::new(),
                write_claims: Vec::new(),
                effort_bucket: None,
            };
            hub_call::create(
                invocation,
                "domain.task.create",
                EntityKey::Task(key),
                args.actor,
                &doc,
                args.retry,
            )
        }
        Command::Show(args) => hub_call::show(invocation, group, args.task),
        Command::List(List { status: Some(_) }) => {
            Err(word_not_built(invocation, "--status", DEV5).into())
        }
        Command::List(List { status: None }) => hub_call::list(invocation, group),
        Command::Edit(args) => hub_call::transition(
            invocation,
            group,
            EntityRef::Task(hub_call::key(&args.task, group)?),
            &args.to,
            args.retry,
        ),
        Command::Prove => Err(not_built(invocation, DEV5).into()),
    }
}
