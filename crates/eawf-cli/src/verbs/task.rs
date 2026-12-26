//! `eawf task`: create, show, list, edit and prove Tasks.

use clap::{Args, Subcommand};
use eawf_model::domain::TaskCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::ErrorCode;
use eawf_model::keys::TaskKey;
use eawf_model::plan::EffortBucket;
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV5, Invocation, not_built, word_not_built};
use crate::hub_call::{self, Retry};
use crate::usage::{self, Failure};

/// The effort buckets by their wire names, smallest first.
const EFFORT_BUCKETS: [(&str, EffortBucket); 5] = [
    ("XS", EffortBucket::Xs),
    ("S", EffortBucket::S),
    ("M", EffortBucket::M),
    ("L", EffortBucket::L),
    ("XL", EffortBucket::Xl),
];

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

    /// The Task's size: XS, S, M, L or XL; a sized route such as
    /// implement@XS matches it.
    #[arg(long, value_name = "SIZE")]
    pub effort_bucket: Option<String>,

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
/// not hold. Refuses an `--effort-bucket` outside the five sizes with
/// `schema_validation_failed`, exit 2, before the hub is called.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Task;
    match command {
        Command::Create(args) => {
            let key: TaskKey = hub_call::key(&args.task, group)?;
            let effort_bucket = args
                .effort_bucket
                .map(|name| effort_bucket(&name, invocation))
                .transpose()?;
            let doc = TaskCreateDoc {
                key: key.clone(),
                title: args.title,
                kind: args.kind,
                intent: args.intent,
                criteria: Vec::new(),
                write_claims: Vec::new(),
                effort_bucket,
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

/// Reads the `--effort-bucket` value `name`.
///
/// # Errors
///
/// Prints the refusal of a name outside [`EFFORT_BUCKETS`], naming the
/// five, and returns its failure, exit 2.
fn effort_bucket(name: &str, invocation: &Invocation) -> Result<EffortBucket, Failure> {
    EFFORT_BUCKETS
        .into_iter()
        .find_map(|(known, bucket)| (known == name).then_some(bucket))
        .ok_or_else(|| {
            hub_call::refuse(
                invocation,
                vec![hub_call::refusal(
                    ErrorCode::SchemaValidationFailed,
                    format!("{name:?} is not an effort bucket"),
                    Some("--effort-bucket".to_owned()),
                    &usage::valid_values(EFFORT_BUCKETS.map(|(known, _)| known)),
                )],
            )
        })
}
