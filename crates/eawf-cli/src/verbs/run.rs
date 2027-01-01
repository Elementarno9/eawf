//! `eawf run`: create, show, list, edit, cancel, dispatch and report Runs.

use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::domain::RunCreateDoc;
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::{ErrorCode, OkStatus, SuccessEnvelope, render_json};
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::projection::RouteReadParams;
use eawf_model::runtime_ops::{
    self, RunControl, RunControlAnswer, RunControlParams, SessionFallbackCause, TaskDispatchAnswer,
    TaskDispatchParams,
};
use eawf_model::status::{EntityRef, Lifecycle as _};
use eawf_model::urn::EntityKey;
use eawf_model::worker::AgentReport;
use eawf_store::error::StoreError;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{DEV8, Invocation, run_records, word_not_built};
use crate::hub_call::{self, Hub, Retry, plain};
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
/// route, to which `show` adds the Run's activity from the log, `create`
/// admits a Run, `edit` sends a transition, `dispatch` starts a worker Run
/// for a Task, `cancel` stops a live Run and `report` prints the report a
/// Run ended with.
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
                return Err(word_not_built(invocation, flag, DEV8).into());
            }
            show(args.run, invocation)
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
    let found = run_records::report(&repo, &run).map_err(|error| unreadable(invocation, &error))?;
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
    if invocation.json {
        print_json(invocation, &report)
    } else {
        report_text(&report, &mut io::stdout().lock())
            .map_err(|error| Failure::Defect(format!("cannot write the report: {error}")))
    }
}

/// Prints the Run `key` names: the hub's `run.detail` facts, then what the
/// repository's log holds about its work, which JSON mode adds to the
/// result as `activity`. The log is read first, so a refusal of it prints
/// nothing of the Run.
///
/// # Errors
///
/// Returns the failures of [`hub_call::repository`] and of the hub call,
/// among them exit 1 for an unknown Run; prints the refusal and returns
/// [`Failure::Exit`] when the log cannot be read; returns a defect when
/// stdout cannot be written.
fn show(key: String, invocation: &Invocation) -> Result<(), Failure> {
    let repo = hub_call::repository(invocation)?;
    let activity =
        run_records::activity(&repo, &key).map_err(|error| unreadable(invocation, &error))?;
    if !invocation.json {
        hub_call::route(invocation, ROUTE, Some(key), "run")?;
        return activity
            .text(&mut io::stdout().lock())
            .map_err(|error| Failure::Defect(format!("cannot write the Run: {error}")));
    }
    let params = RouteReadParams {
        route: ROUTE.to_owned(),
        cwd: repo.main_root,
        repo: None,
        key: Some(key),
        filter: None,
        limit: None,
        window: None,
    };
    let answer = Hub::connect(invocation)?.ask("projection.read", &params)?;
    let defect = |error: serde_json::Error| Failure::Defect(error.to_string());
    let mut result = serde_json::to_value(&answer).map_err(defect)?;
    let Some(fields) = result.as_object_mut() else {
        return Err(Failure::Defect(format!("{ROUTE} answered no object")));
    };
    fields.insert(
        "activity".to_owned(),
        serde_json::to_value(&activity).map_err(defect)?,
    );
    print_json(invocation, &result)
}

/// Prints the refusal of a log the store cannot read.
fn unreadable(invocation: &Invocation, error: &StoreError) -> Failure {
    hub_call::refuse(
        invocation,
        vec![hub_call::refusal(
            error.code(),
            error.to_string(),
            None,
            "run eawf doctor",
        )],
    )
}

/// Prints `result` in the success envelope of the verb.
///
/// # Errors
///
/// Returns a defect when `result` does not serialize or stdout cannot be
/// written.
fn print_json(invocation: &Invocation, result: &impl Serialize) -> Result<(), Failure> {
    let envelope = SuccessEnvelope {
        status: OkStatus::Ok,
        operation: invocation.verb.clone(),
        result,
    };
    let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
    writeln!(io::stdout().lock(), "{text}")
        .map_err(|error| Failure::Defect(format!("cannot write the result: {error}")))
}

/// Writes `report` for a reader: its verdict and summary, one line per
/// criterion with its evidence, then the changed paths, the kept
/// artifacts, the follow-ups and the question set, each only when given.
/// Each value the worker wrote is [`plain`], so none can pass for a line of
/// the report.
fn report_text(report: &AgentReport, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "verdict: {}", wire_name(&report.verdict)?)?;
    writeln!(out, "summary: {}", plain(&report.summary))?;
    for criterion in &report.criteria {
        writeln!(
            out,
            "criterion {}  {}  {}",
            criterion.id,
            wire_name(&criterion.outcome)?,
            plain(&criterion.evidence_refs.join(", "))
        )?;
    }
    for path in &report.changed_paths {
        writeln!(out, "changed: {}", plain(path.as_str()))?;
    }
    for artifact in &report.artifacts {
        writeln!(
            out,
            "artifact: {} ({})",
            plain(artifact.path.as_str()),
            wire_name(&artifact.kind)?
        )?;
    }
    for followup in &report.followups {
        writeln!(out, "followup: {}", plain(followup))?;
    }
    if let Some(set) = &report.question_set {
        writeln!(out, "questions: {} {}", set.key, plain(&set.title))?;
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
