//! `eawf run`: create, show, list, edit, cancel, dispatch and report Runs.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_model::domain::RunCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::RunKey;
use eawf_model::status::EntityRef;
use eawf_model::urn::EntityKey;

use super::{DEV4, DEV5, Invocation, VERSION, not_built};
use crate::hub_call::{self, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf run`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a Run.
    Create(Create),
    /// Print one Run, its transcript or its static page.
    Show(Show),
    /// List the Runs.
    List,
    /// Move a Run to another status.
    Edit(Edit),
    /// Ask a Run to stop.
    Cancel,
    /// Start a planned Task as a new Run.
    Dispatch,
    /// Print a Run's report.
    Report,
}

/// Arguments of `eawf run create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The new Run's key.
    #[arg(value_name = "RUN")]
    pub run: String,

    /// The Task the Run works for.
    #[arg(long, value_name = "TASK")]
    pub task: Option<String>,

    /// The skill job the Run works for.
    #[arg(long, value_name = "JOB")]
    pub job: Option<String>,

    /// The Run this one retries.
    #[arg(long, value_name = "RUN")]
    pub retry_of: Option<String>,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf run show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The Run's key.
    #[arg(value_name = "RUN")]
    pub run: String,

    /// Print the Run's transcript.
    #[arg(long)]
    pub transcript: bool,

    /// Write the Run's static page.
    #[arg(long)]
    pub html: bool,

    /// Write to this file instead of the default path.
    #[arg(long, value_name = "path")]
    pub out: Option<PathBuf>,

    /// Print every transcript entry in full.
    #[arg(long)]
    pub full: bool,

    /// Keep printing new entries until the Run ends.
    #[arg(long)]
    pub follow: bool,

    /// Open the written page.
    #[arg(long)]
    pub open: bool,
}

/// Arguments of `eawf run edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The Run's key.
    #[arg(value_name = "RUN")]
    pub run: String,

    /// The status to move to.
    #[arg(long, value_name = "STATUS")]
    pub to: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// The projection route the Run reads use.
const ROUTE: &str = "run.detail";

/// Runs `eawf run` and its verbs: `show` and `list` read the `run.detail`
/// route, `create` admits a Run and `edit` sends a transition.
///
/// # Errors
///
/// Returns the usage error of a malformed key or status, the failures of
/// the hub call, and the usage error of a verb or a `show` flag whose
/// handler this build does not hold, naming the release planned to build
/// it.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Run;
    match command {
        Command::Create(args) => {
            let key: RunKey = hub_call::key(&args.run, group)?;
            let doc = RunCreateDoc {
                key: key.clone(),
                task_key: args
                    .task
                    .map(|task| hub_call::key(&task, EntityGroup::Task))
                    .transpose()?,
                job_key: args
                    .job
                    .map(|job| {
                        job.parse().map_err(|_| {
                            Failure::from(UsageError {
                                message: format!("{job} is not a job key"),
                                entity_ref: Some(job.clone()),
                                remediation: "a job key looks like JOB-0001".to_owned(),
                            })
                        })
                    })
                    .transpose()?,
                retry_of: args
                    .retry_of
                    .map(|run| hub_call::key(&run, group))
                    .transpose()?,
            };
            hub_call::create(
                invocation,
                "domain.run.create",
                EntityKey::Run(key),
                args.actor,
                &doc,
                args.retry,
            )
        }
        Command::Show(args) => {
            if let Some(flag) = unbuilt_flag(&args) {
                return Err(UsageError {
                    message: format!("eawf run show {flag} has no handler in this build"),
                    entity_ref: Some(flag.to_owned()),
                    remediation: format!("not built in {VERSION}; planned for {DEV5}"),
                }
                .into());
            }
            hub_call::route(invocation, ROUTE, Some(args.run), "run")
        }
        Command::List => hub_call::route(invocation, ROUTE, None, "run"),
        Command::Edit(args) => hub_call::transition(
            invocation,
            group,
            EntityRef::Run(hub_call::key(&args.run, group)?),
            &args.to,
            args.retry,
        ),
        Command::Cancel | Command::Dispatch | Command::Report => {
            Err(not_built(invocation, DEV4).into())
        }
    }
}

/// Returns the first flag of `run show` that reads the transcript or
/// writes the static page, which the console release builds.
fn unbuilt_flag(args: &Show) -> Option<&'static str> {
    [
        (args.transcript, "--transcript"),
        (args.html, "--html"),
        (args.out.is_some(), "--out"),
        (args.full, "--full"),
        (args.follow, "--follow"),
        (args.open, "--open"),
    ]
    .into_iter()
    .find_map(|(given, flag)| given.then_some(flag))
}
