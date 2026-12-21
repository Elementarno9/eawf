//! The `planning.plan_revision` operations: submit, with its dry run, and
//! approve and apply, which need a sealed operator approval that no hub
//! path files yet, so both answer `protected_approval_required`.

use std::path::Path;
use std::sync::Arc;

use eawf_model::domain::MutationResult;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::PlanRevisionKey;
use eawf_model::plan::{
    self, ApplyPlanParams, ApprovePlanParams, PlanRevisionProposal, SubmitPlanParams,
};
use eawf_model::status::PlanRevisionStatus;
use eawf_store::record::{Body, PlanSubmitted};
use serde_json::Value;

use super::domain::{Stop, envelope, mutate, refusal, refused, stamped};
use super::{Call, Method, Reply, params};
use crate::index::{EntityKind, Index, RunsLoaded};
use crate::jsonrpc::RpcError;
use crate::resolve::repo_for;
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "planning.plan_revision.apply",
        handler: apply,
    },
    Method {
        name: "planning.plan_revision.approve",
        handler: approve,
    },
    Method {
        name: "planning.plan_revision.submit",
        handler: submit,
    },
];

/// The note a dry run's answer carries.
const DRY_RUN_NOTE: &str = "dry run: every plan rule ran and nothing was written";

/// Files a PlanRevision that passes every plan rule, VALIDATED; with
/// `dry_run`, runs the same rules and answers what a submit would, writing
/// nothing.
fn submit(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "planning.plan_revision.submit";
        let request: SubmitPlanParams = params(call.params.clone())?;
        if request.dry_run {
            let cwd = request.cwd.clone();
            return dry_run(&call.hub, operation, &cwd, request).await;
        }
        let (request, stamp) =
            stamped::<SubmitPlanParams>(operation, call.params, |r| &r.idempotency_key)?;
        let cwd = request.cwd.clone();
        let actor = request.actor.clone();
        mutate(
            &call.hub,
            &cwd,
            &actor,
            stamp.clone(),
            move |index, _, runs| -> Result<Body, Stop> {
                let errors = plan_refusals(index, &request.proposal, runs);
                if !errors.is_empty() {
                    return Err(Stop::Refused(errors));
                }
                Ok(Body::PlanSubmitted(PlanSubmitted {
                    request: stamp,
                    status: PlanRevisionStatus::Validated,
                    proposal: Box::new(request.proposal),
                }))
            },
        )
        .await
    })
}

/// Answers a dry run of `request`: every plan rule against the current
/// state of its repository, with no record, event or idempotency entry,
/// so its key is never read and it never replays.
async fn dry_run(
    hub: &Arc<Hub>,
    operation: &str,
    cwd: &Path,
    request: SubmitPlanParams,
) -> Result<Value, RpcError> {
    let state = match repo_for(hub, cwd).await {
        Ok(state) => state,
        Err(failure) => return refused(operation, failure),
    };
    let runs = match state.load_runs().await {
        Ok(runs) => runs,
        Err(error) => return Err(RpcError::Internal(error.to_string())),
    };
    let errors = tokio::task::spawn_blocking(move || {
        state.read(|index| plan_refusals(index, &request.proposal, runs))
    })
    .await
    .map_err(|error| RpcError::Internal(error.to_string()))?;
    if !errors.is_empty() {
        return refused(operation, Stop::Refused(errors));
    }
    envelope(
        operation,
        None,
        Some(1),
        &MutationResult {
            receipt: None,
            replayed: false,
            dry_run: true,
        },
        vec![DRY_RUN_NOTE.to_owned()],
    )
}

/// Every refusal of `proposal`: the plan rules of the proposal itself,
/// then the rules against the repository's state: its key must be free
/// and the revision it repairs must exist. `runs` proves the index holds
/// its run stream, as every revision read asks.
fn plan_refusals(
    index: &Index,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Vec<DomainError> {
    let mut errors = plan::check(proposal);
    let key = proposal.key.to_string();
    if let Some(revision) = index.revision(EntityKind::PlanRevision, &key, runs) {
        errors.push(DomainError {
            code: ErrorCode::RevisionConflict,
            message: format!("{key} is filed already, at revision {revision}"),
            entity_ref: Some(key),
            guard: None,
            remediation: "submit the revision under a free key, naming the filed one as its parent"
                .to_owned(),
        });
    }
    if let Some(parent) = &proposal.parent_key
        && index
            .revision(EntityKind::PlanRevision, parent.as_str(), runs)
            .is_none()
    {
        errors.push(DomainError {
            code: ErrorCode::IdentityNotFound,
            message: format!("the parent revision {parent} does not exist in this repository"),
            entity_ref: Some(parent.to_string()),
            guard: None,
            remediation: "name a filed PlanRevision as parent_key, or none".to_owned(),
        });
    }
    errors
}

/// Refuses every approval: it needs a sealed operator approval, which no
/// hub path files yet.
fn approve(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "planning.plan_revision.approve";
        let (request, _) =
            stamped::<ApprovePlanParams>(operation, call.params, |r| &r.idempotency_key)?;
        needs_approval(&call.hub, operation, &request.cwd, &request.key).await
    })
}

/// Refuses every apply: it needs an APPROVED revision, which only a sealed
/// operator approval makes.
fn apply(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "planning.plan_revision.apply";
        let (request, _) =
            stamped::<ApplyPlanParams>(operation, call.params, |r| &r.idempotency_key)?;
        needs_approval(&call.hub, operation, &request.cwd, &request.key).await
    })
}

/// Answers `protected_approval_required` about `key` in the repository
/// `cwd` lies in, once the repository resolves.
async fn needs_approval(
    hub: &Arc<Hub>,
    operation: &str,
    cwd: &Path,
    key: &PlanRevisionKey,
) -> Result<Value, RpcError> {
    if let Err(failure) = repo_for(hub, cwd).await {
        return refused(operation, failure);
    }
    refused(
        operation,
        refusal(
            ErrorCode::ProtectedApprovalRequired,
            key.as_str(),
            format!(
                "{key} needs the operator's sealed plan approval, which this hub cannot file yet"
            ),
            "approve the plan through the plan question once the hub files it",
        ),
    )
}
