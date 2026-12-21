//! `eawf plan`: submit, approve, apply, show and list PlanRevisions.

use clap::{Args, Subcommand};
use eawf_model::entity_read::EntityGroup;
use eawf_model::keys::PlanRevisionKey;
use eawf_model::plan::{ApplyPlanParams, ApprovePlanParams, SubmitPlanParams};

use super::Invocation;
use crate::hub_call::{self, Hub, Retry};
use crate::payload::{self, Payload, PayloadArgs};
use crate::usage::Failure;

/// The verbs of `eawf plan`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Submit a PlanRevision proposal read from a payload file.
    Submit(Submit),
    /// Approve a PlanRevision.
    Approve(Approve),
    /// Apply an approved PlanRevision to its Milestone.
    Apply(Apply),
    /// Print one PlanRevision.
    Show(Show),
    /// List the PlanRevisions.
    List,
}

/// Arguments of `eawf plan submit`.
#[derive(Debug, Args)]
pub struct Submit {
    /// The flags of a payload verb.
    #[command(flatten)]
    pub payload: PayloadArgs,

    /// The idempotency key to send instead of the payload's own.
    #[arg(long, value_name = "key")]
    pub idempotency_key: Option<String>,
}

/// Arguments of `eawf plan approve`.
#[derive(Debug, Args)]
pub struct Approve {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf plan apply`.
#[derive(Debug, Args)]
pub struct Apply {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf plan show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,
}

/// Runs `eawf plan` and its verbs: `plan submit --example` prints the
/// example request, and `plan submit --check` validates the payload file
/// and has the hub run every plan rule on it with `dry_run`, writing
/// nothing.
///
/// # Errors
///
/// Returns the usage error of a missing payload file or a malformed key,
/// the refusals of a payload file that fails its schema (exit 2), the
/// failures of the hub call, and the defect of an example that does not
/// build.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Plan;
    match command {
        Command::Submit(args) if args.payload.example => {
            payload::print_example(Payload::SubmitPlanParams)
        }
        Command::Submit(args) => submit(&args, invocation),
        Command::Approve(args) => {
            let key: PlanRevisionKey = hub_call::key(&args.plan, group)?;
            let repo = hub_call::repository(invocation)?;
            let mut hub = Hub::connect(invocation)?;
            let request = ApprovePlanParams {
                expected_revision: hub.revision(&repo, group, key.as_str())?,
                cwd: repo.main_root,
                key,
                idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
            };
            hub.finish(
                "planning.plan_revision.approve",
                &request,
                hub_call::receipt_text,
            )
        }
        Command::Apply(args) => {
            let key: PlanRevisionKey = hub_call::key(&args.plan, group)?;
            let repo = hub_call::repository(invocation)?;
            let mut hub = Hub::connect(invocation)?;
            let request = ApplyPlanParams {
                expected_revision: hub.revision(&repo, group, key.as_str())?,
                cwd: repo.main_root,
                key,
                idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
            };
            hub.finish(
                "planning.plan_revision.apply",
                &request,
                hub_call::receipt_text,
            )
        }
        Command::Show(args) => hub_call::show(invocation, group, args.plan),
        Command::List => hub_call::list(invocation, group),
    }
}

/// Sends the payload file as `planning.plan_revision.submit`, from the
/// repository the command runs in; `--check` sends it as a dry run.
fn submit(args: &Submit, invocation: &Invocation) -> Result<(), Failure> {
    let path = payload::from_spec(invocation, &args.payload)?;
    let mut request: SubmitPlanParams = payload::read(Payload::SubmitPlanParams, path)
        .map_err(|errors| hub_call::refuse(invocation, errors))?;
    let repo = hub_call::repository(invocation)?;
    request.cwd = repo.main_root;
    request.dry_run = args.payload.check;
    if let Some(key) = &args.idempotency_key {
        request.idempotency_key.clone_from(key);
    }
    Hub::connect(invocation)?.finish(
        "planning.plan_revision.submit",
        &request,
        hub_call::receipt_text,
    )
}
