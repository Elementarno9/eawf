//! `eawf run`: create, show, list, edit, cancel, dispatch and report Runs.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_layout::RuntimeKind;
use eawf_model::domain::RunCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::{ErrorCode, OkStatus, SuccessEnvelope, render_json};
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::rows::BlobRef;
use eawf_model::runtime_ops::{
    self, RunControl, RunControlAnswer, RunControlParams, SessionFallbackCause, TaskDispatchAnswer,
    TaskDispatchParams,
};
use eawf_model::status::{EntityRef, Lifecycle as _};
use eawf_model::urn::EntityKey;
use eawf_model::worker::AgentReport;
use eawf_store::blob;
use eawf_store::error::StoreError;
use eawf_store::log::replay_state;
use eawf_store::record::{Body, Kind, Payload, RunReport};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{DEV6, Invocation, word_not_built};
use crate::hub_call::{self, Hub, Retry};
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
    Cancel(Cancel),
    /// Start a planned Task as a new Run.
    Dispatch(Dispatch),
    /// Print a Run's report.
    Report(Report),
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

/// Arguments of `eawf run cancel`.
#[derive(Debug, Args)]
pub struct Cancel {
    /// The Run's key.
    #[arg(value_name = "RUN")]
    pub run: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf run dispatch`.
#[derive(Debug, Args)]
pub struct Dispatch {
    /// The Task to start.
    #[arg(value_name = "TASK")]
    pub task: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf run report`.
#[derive(Debug, Args)]
pub struct Report {
    /// The Run's key.
    #[arg(value_name = "RUN")]
    pub run: String,
}

/// The projection route the Run reads use.
const ROUTE: &str = "run.detail";

/// The operation `run dispatch` sends.
const DISPATCH: &str = "runtime.task.dispatch";

/// The operation `run cancel` sends.
const CONTROL: &str = "runtime.run.control.request";

/// Runs `eawf run` and its verbs: `show` and `list` read the `run.detail`
/// route, `create` admits a Run, `edit` sends a transition, `dispatch`
/// starts a worker Run for a Task, `cancel` stops a live Run and `report`
/// prints the report a Run ended with.
///
/// # Errors
///
/// Returns the usage error of a malformed key or status, the failures of
/// the hub call, among them `run_admission_refused` with exit 3 for a
/// dispatch whose Run stays queued, and the usage error of a verb or a
/// `show` flag whose handler this build does not hold, naming the release
/// planned to build it.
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
                return Err(word_not_built(invocation, flag, DEV6).into());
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
        Command::Dispatch(args) => {
            let task: TaskKey = hub_call::key(&args.task, EntityGroup::Task)?;
            let repo = hub_call::repository(invocation)?;
            let request = TaskDispatchParams {
                cwd: repo.main_root,
                task,
                idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
            };
            Hub::connect(invocation)?.finish(DISPATCH, &request, dispatch_text)
        }
        Command::Cancel(args) => {
            let run: RunKey = hub_call::key(&args.run, group)?;
            let repo = hub_call::repository(invocation)?;
            let request = RunControlParams {
                cwd: repo.main_root,
                run,
                control: RunControl::Cancel,
                idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
            };
            Hub::connect(invocation)?.finish(CONTROL, &request, control_text)
        }
        Command::Report(args) => report(&args, invocation),
    }
}

/// Prints the report the Run `args` names ended with, read without the
/// hub from the repository's state log, or from the blob a large report
/// moved to: the `AgentReport` as the envelope's result in JSON mode.
///
/// # Errors
///
/// Returns the usage error of a malformed key and the failures of
/// [`hub_call::repository`]; prints the refusal and returns
/// [`Failure::Exit`] when the log cannot be read or holds no report of
/// the Run; returns a defect when stdout cannot be written.
fn report(args: &Report, invocation: &Invocation) -> Result<(), Failure> {
    let run: RunKey = hub_call::key(&args.run, EntityGroup::Run)?;
    let repo = hub_call::repository(invocation)?;
    let store_refusal = |error: StoreError| {
        hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                error.code(),
                error.to_string(),
                None,
                "run eawf doctor",
            )],
        )
    };
    let mut reports = Vec::new();
    replay_state(
        &repo.runtime_path(RuntimeKind::Log),
        |record| match record.payload {
            Payload::Inline(Body::RunReport(body)) => reports.push(Stored::Inline(body)),
            Payload::Blob {
                kind: Kind::RunReport,
                blob,
            } => reports.push(Stored::Blob(blob)),
            Payload::Inline(_) | Payload::Blob { .. } => {}
        },
    )
    .map_err(store_refusal)?;
    let blobs = repo.runtime_path(RuntimeKind::Blobs);
    let mut found = None;
    // The last report of the Run wins, so the newest is read first.
    for stored in reports.into_iter().rev() {
        let body = stored.read(&blobs).map_err(store_refusal)?;
        if body.run == run {
            found = Some(body.report);
            break;
        }
    }
    let Some(report) = found else {
        return Err(hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::IdentityNotFound,
                format!("{run} has no report"),
                Some(run.to_string()),
                "a Run has a report once its worker ends with one; eawf run show names its status",
            )],
        ));
    };
    let defect = |error: io::Error| Failure::Defect(format!("cannot write the report: {error}"));
    let mut out = io::stdout().lock();
    if invocation.json {
        let envelope = SuccessEnvelope {
            status: OkStatus::Ok,
            operation: invocation.verb.clone(),
            result: &report,
        };
        let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
        writeln!(out, "{text}").map_err(defect)
    } else {
        report_text(&report, &mut out).map_err(defect)
    }
}

/// A `run.report` record of the state log: its body, or the blob the log
/// moved a large body to.
enum Stored {
    Inline(Box<RunReport>),
    Blob(BlobRef),
}

impl Stored {
    /// Returns the record's body, read from the blobs folder `blobs` when
    /// the log moved it there.
    ///
    /// # Errors
    ///
    /// Returns the store's refusal of a blob that cannot be read, and
    /// [`StoreError::Record`] for a blob that is no `run.report` body.
    fn read(self, blobs: &Path) -> Result<RunReport, StoreError> {
        match self {
            Self::Inline(body) => Ok(*body),
            Self::Blob(blob) => {
                serde_json::from_slice(&blob::read(blobs, &blob)?).map_err(|error| {
                    StoreError::Record {
                        seq: None,
                        field: None,
                        reason: format!("the run.report blob {}: {error}", blob.blob.as_str()),
                    }
                })
            }
        }
    }
}

/// Writes `report` for a reader: its verdict and summary, one line per
/// criterion with its evidence, then the changed paths, the kept
/// artifacts, the follow-ups and the question set, each only when given.
fn report_text(report: &AgentReport, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "verdict: {}", wire_name(&report.verdict)?)?;
    writeln!(out, "summary: {}", report.summary)?;
    for criterion in &report.criteria {
        writeln!(
            out,
            "criterion {}  {}  {}",
            criterion.id,
            wire_name(&criterion.outcome)?,
            criterion.evidence_refs.join(", ")
        )?;
    }
    for path in &report.changed_paths {
        writeln!(out, "changed: {}", path.as_str())?;
    }
    for artifact in &report.artifacts {
        writeln!(
            out,
            "artifact: {} ({})",
            artifact.path.as_str(),
            wire_name(&artifact.kind)?
        )?;
    }
    for followup in &report.followups {
        writeln!(out, "followup: {followup}")?;
    }
    if let Some(set) = &report.question_set {
        writeln!(out, "questions: {} {}", set.key, set.title)?;
    }
    Ok(())
}

/// Returns the name the wire gives the unit variant `value`.
///
/// # Errors
///
/// Returns an error when `value` does not serialize to a string.
fn wire_name(value: &impl Serialize) -> io::Result<String> {
    let value = serde_json::to_value(value).map_err(io::Error::other)?;
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other(format!("{value} is no variant name")))
}

/// Reads the answer of `operation` as its result type `T`: the client
/// keeps the runtime answers as the JSON the hub sent.
///
/// # Errors
///
/// Returns an error naming the operation when the answer is not a `T`.
fn runtime_answer<T: DeserializeOwned>(operation: &str, answer: &Answer) -> io::Result<T> {
    let value = serde_json::to_value(answer).map_err(io::Error::other)?;
    serde_json::from_value(value).map_err(|error| {
        io::Error::other(format!("the {operation} answer cannot be read: {error}"))
    })
}

/// Writes the Run a dispatch started, or the session that takes the Task.
fn dispatch_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let answer: TaskDispatchAnswer = runtime_answer(DISPATCH, answer)?;
    let replayed = if answer.replayed { " (replayed)" } else { "" };
    match answer.dispatch {
        runtime_ops::Dispatch::Run(run) => {
            writeln!(out, "{} dispatched as {run}{replayed}", answer.task)
        }
        runtime_ops::Dispatch::Session(fallback) => writeln!(
            out,
            "{} runs in your session: {}",
            answer.task,
            match fallback.cause {
                SessionFallbackCause::LoginUnset => "no worker login is set",
                SessionFallbackCause::LoginNone => "the login is none",
                SessionFallbackCause::Unavailable => "no worker runtime is certified here",
            }
        ),
    }
}

/// Writes the controlled Run and the status the control left it in.
fn control_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let answer: RunControlAnswer = runtime_answer(CONTROL, answer)?;
    let replayed = if answer.replayed { " (replayed)" } else { "" };
    writeln!(out, "{}  {}{replayed}", answer.run, answer.status.as_str())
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
