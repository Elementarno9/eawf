//! The `planning.plan_revision` operations: submit, with its dry run, which
//! opens the plan question; approve, which cites the operator's sealed
//! answer to that question, as nothing else approves a plan; and apply,
//! which applies a plan the operator approved when the hub that sealed the
//! answer did not.

use std::path::Path;
use std::sync::Arc;

use eawf_model::domain::{MutationResult, Receipt};
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{BatchKey, PlanRevisionKey, ProjectCode, QuestionSetKey, TaskKey};
use eawf_model::plan::{
    ApplyPlanParams, ApprovePlanParams, PlanRevisionProposal, SubmitPlanParams,
};
use eawf_model::question::{
    OptionEffect, PlanChange, Question, QuestionSet, QuestionStatus, plan_question,
};
use eawf_model::rows::BatchRow;
use eawf_model::status::{EntityRef, Lifecycle as _, PlanRevisionStatus};
use eawf_store::record::{Body, PlanSubmitted, QuestionSetOpened, RequestStamp};
use serde_json::{Value, json};

use super::domain::{Stop, commit, envelope, refusal, refused, stamped, store_refusal};
use super::{Call, Method, Reply, effect, params, plan_apply, question};
use crate::index::{EntityKind, Index, RunsLoaded};
use crate::jsonrpc::RpcError;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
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

/// Files a PlanRevision that passes every plan rule, VALIDATED, and opens
/// its plan question; with `dry_run`, runs the same rules and answers what a
/// submit would, writing nothing.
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
        let SubmitPlanParams {
            cwd,
            proposal,
            actor,
            ..
        } = request;
        let key = proposal.key.clone();
        let filed = commit(
            &call.hub,
            &cwd,
            &actor,
            stamp.clone(),
            move |index, project, runs| -> Result<Body, Stop> {
                submission(index, project, stamp, proposal, runs).map_err(Stop::Refused)
            },
        )
        .await;
        let (receipt, replayed) = match filed {
            Ok(filed) => filed,
            Err(stop) => return refused(operation, stop),
        };
        let (question, warnings) = match ask_after(&call.hub, &cwd, &key).await {
            Ok(question) => (question, Vec::new()),
            // The plan is filed, so the answer is no refusal.
            Err(stop) => {
                tracing::warn!(plan = key.as_str(), ?stop, "the plan question did not open");
                let warning = format!(
                    "{key} is filed, but its plan question did not open: {}; send the same request again to open it",
                    effect::reason(stop)
                );
                (None, vec![warning])
            }
        };
        envelope(
            operation,
            receipt.revision_before,
            receipt.revision_after,
            &MutationResult {
                receipt: Some(receipt),
                replayed,
                dry_run: false,
                question,
            },
            warnings,
        )
    })
}

/// Opens the plan question of the submitted plan `key` as [`ask`] does, in
/// the repository `cwd` lies in. The inbox then holds no notice about a
/// plan the submit superseded, or whose question it opened.
async fn ask_after(
    hub: &Arc<Hub>,
    cwd: &Path,
    key: &PlanRevisionKey,
) -> Result<Option<QuestionSetKey>, Stop> {
    let state = repo_for(hub, cwd).await?;
    let asked = ask(&state, key).await;
    let runs = state
        .load_runs()
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    effect::clear_settled(&state, runs).await;
    asked
}

/// Opens the plan question of the PlanRevision `key` of `state`, unless it
/// has one: a plan is asked about once, whatever became of the answer.
///
/// Returns the key of the set that holds its question; `None` for a plan
/// without one that is no longer VALIDATED.
///
/// # Errors
///
/// Stops as [`question::filed`] does, and with the refusals of
/// [`question_of`], which open no question.
pub(crate) async fn ask(
    state: &RepoState,
    key: &PlanRevisionKey,
) -> Result<Option<QuestionSetKey>, Stop> {
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(state, &error))?;
    let (set, question) = match state.read(|index| {
        if let Some((opened, _)) = effect::asked(index, key) {
            return Ok(Err(Some(opened.set.key.clone())));
        }
        match index.plan(key.as_str()) {
            Some((proposal, PlanRevisionStatus::Validated)) => {
                question_of(index, state.project(), proposal, runs).map(Ok)
            }
            _ => Ok(Err(None)),
        }
    })? {
        Ok(question) => question,
        Err(settled) => return Ok(settled),
    };
    let stamp = question_stamp(key)?;
    let opened = question::filed(state, &alone, stamp, set, vec![question]).await?;
    Ok(Some(opened.set.key))
}

/// The plan question of `proposal`, with keys the hub replaces. It shows the
/// rows of [`plan_apply::judge`], which are those an apply writes, so an
/// approval changes nothing the question leaves out.
///
/// # Errors
///
/// Stops with the findings of a plan that cannot be applied, and with the
/// refusals of [`plan_question`].
pub(crate) fn question_of(
    index: &Index,
    project: &ProjectCode,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Result<(QuestionSet, Question), Stop> {
    let applied = plan_apply::judge(index, project, proposal, runs).map_err(Stop::Refused)?;
    let filed = |entity: EntityRef| index.status(&entity, runs).is_some();
    let promoted: Vec<TaskKey> = applied
        .tasks
        .iter()
        .map(|task| task.key.clone())
        .filter(|key| filed(EntityRef::Task(key.clone())))
        .collect();
    let milestone = &applied.milestone.key;
    let emptied = index.emptied_by(&applied.cancelled);
    let adopted_batches: Vec<BatchKey> = applied
        .batches
        .iter()
        .map(|batch| batch.key.clone())
        .filter(|key| filed(EntityRef::Batch(key.clone())))
        .collect();
    let kept: Vec<BatchRow> = index
        .batches_there(milestone.as_str())
        .filter(|row| !emptied.contains(&row.key) && !adopted_batches.contains(&row.key))
        .cloned()
        .collect();
    let change = PlanChange {
        supersedes: applied.supersedes.as_ref(),
        milestone: &applied.milestone,
        adopted: filed(EntityRef::Milestone(milestone.clone())),
        batches: &applied.batches,
        tasks: &applied.tasks,
        promoted: &promoted,
        cancelled: &applied.cancelled,
        emptied: &emptied,
        adopted_batches: &adopted_batches,
        kept: &kept,
        rivals: index
            .validated_for(milestone)
            .any(|plan| plan.key != proposal.key),
    };
    let digest = effect::digest(proposal)?;
    plan_question(proposal, digest, next_parent(index, proposal), &change)
        .map_err(|error| Stop::Refused(vec![error]))
}

/// The hub's own request that opens the plan question of `key`.
fn question_stamp(key: &PlanRevisionKey) -> Result<RequestStamp, Stop> {
    RequestStamp::new(
        question::OPEN,
        &format!("plan.question:{key}"),
        &json!({ "key": key }),
    )
    .map_err(|error| Stop::Internal(error.to_string()))
}

/// The revision a plan that takes the place of `proposal` names as its
/// parent: the APPLIED plan of the Milestone when there is one, as only its
/// child changes an ACTIVE Milestone, else `proposal` itself.
pub(crate) fn next_parent<'p>(
    index: &'p Index,
    proposal: &'p PlanRevisionProposal,
) -> &'p PlanRevisionKey {
    let milestone = &proposal.body.milestone.key;
    index
        .plans()
        .find(|(plan, status)| {
            *status == PlanRevisionStatus::Applied && plan.body.milestone.key == *milestone
        })
        .map_or(&proposal.key, |(plan, _)| &plan.key)
}

/// Answers a dry run of `request`: every plan rule against the current
/// state of its repository, with no record, event or idempotency entry,
/// so its key is never looked up and it never replays.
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
    // The key is part of the record a submit would write, so of its size;
    // the digest has one length whatever it covers.
    let stamp = RequestStamp::new(operation, &request.idempotency_key, &Value::Null)
        .map_err(|error| RpcError::Internal(error.to_string()))?;
    let submitted = tokio::task::spawn_blocking(move || {
        let project = state.project();
        state.read(|index| submission(index, project, stamp, request.proposal, runs))
    })
    .await
    .map_err(|error| RpcError::Internal(error.to_string()))?;
    if let Err(errors) = submitted {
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
            question: None,
        },
        vec![DRY_RUN_NOTE.to_owned()],
    )
}

/// Builds the record that files `proposal`, VALIDATED, for the request of
/// `stamp`, or returns every refusal of [`plan_refusals`] and that of a
/// record too large to read back, that of its plan question included.
fn submission(
    index: &Index,
    project: &ProjectCode,
    stamp: RequestStamp,
    proposal: PlanRevisionProposal,
    runs: RunsLoaded,
) -> Result<Body, Vec<DomainError>> {
    let mut errors = plan_refusals(index, project, &proposal, runs);
    if errors.is_empty()
        && let Err(stop) = question_fits(index, project, &proposal, runs)
    {
        match stop {
            Stop::Refused(found) => errors.extend(found.into_iter().map(|error| DomainError {
                entity_ref: Some(proposal.key.to_string()),
                ..error
            })),
            Stop::Internal(message) => tracing::error!(%message, "the plan question was not sized"),
        }
    }
    let key = proposal.key.clone();
    let body = Body::PlanSubmitted(PlanSubmitted {
        request: stamp,
        status: PlanRevisionStatus::Validated,
        proposal: Box::new(proposal),
    });
    errors.extend(plan_apply::oversize(&key, &body).err());
    if errors.is_empty() {
        Ok(body)
    } else {
        Err(errors)
    }
}

/// Accepts `proposal` when the record of its plan question is one the index
/// reads back.
fn question_fits(
    index: &Index,
    project: &ProjectCode,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Result<(), Stop> {
    let (set, question) = question_of(index, project, proposal, runs)?;
    question::fits_open(&QuestionSetOpened {
        request: question_stamp(&proposal.key)?,
        set,
        questions: vec![question],
    })
}

/// Every refusal of `proposal` against the repository's state: what
/// [`plan_apply::check`] finds, then its key must be free and the revision
/// it repairs must exist and be of its Milestone, as the submit replaces
/// it. `runs` proves the index holds its run stream, as every revision read
/// asks.
fn plan_refusals(
    index: &Index,
    project: &ProjectCode,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Vec<DomainError> {
    let mut errors = plan_apply::check(index, project, proposal, runs);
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
    let milestone = &proposal.body.milestone.key;
    // The check above names the Milestone of an APPLIED parent itself.
    if let Some((parent, status)) = proposal
        .parent_key
        .as_ref()
        .and_then(|parent| index.plan(parent.as_str()))
        && status != PlanRevisionStatus::Applied
        && parent.body.milestone.key != *milestone
    {
        errors.push(DomainError {
            code: ErrorCode::TransitionGuardFailed,
            message: format!(
                "{} plans {milestone}, and its parent {} plans {}",
                proposal.key, parent.key, parent.body.milestone.key
            ),
            entity_ref: Some(parent.key.to_string()),
            guard: None,
            remediation: "name a PlanRevision of the same Milestone as parent_key, or none"
                .to_owned(),
        });
    }
    errors
}

/// Answers the receipt of the operator's answer that approved a plan, and
/// writes nothing: only that answer approves a plan.
fn approve(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "planning.plan_revision.approve";
        let (request, _) =
            stamped::<ApprovePlanParams>(operation, call.params, |r| &r.idempotency_key)?;
        let cited = async {
            let state = repo_for(&call.hub, &request.cwd).await?;
            let runs = state
                .load_runs()
                .await
                .map_err(|error| store_refusal(&state, &error))?;
            state.read(|index| approval(index, state.project(), &request.key, runs))
        };
        match cited.await {
            Ok((receipt, question, left)) => envelope(
                operation,
                receipt.revision_before,
                receipt.revision_after,
                &MutationResult {
                    receipt: Some(receipt),
                    replayed: true,
                    dry_run: false,
                    question: Some(question),
                },
                left.into_iter().collect(),
            ),
            Err(stop) => refused(operation, stop),
        }
    })
}

/// The receipt of the operator's answer that approved the plan `key`, with
/// the set that holds it and, for a plan that is not applied, a note that
/// says what is left to do: apply it, or why it cannot be applied now and
/// the step that helps, such as a new plan when applying this one would no
/// longer do what the operator approved.
///
/// # Errors
///
/// Stops with `illegal_transition` for a plan that can no longer be
/// approved, and as [`unapproved`] says for one without an approving answer.
fn approval(
    index: &Index,
    project: &ProjectCode,
    key: &PlanRevisionKey,
    runs: RunsLoaded,
) -> Result<(Receipt, QuestionSetKey, Option<String>), Stop> {
    let plan = index.plan(key.as_str());
    if let Some((_, status)) = plan
        && matches!(
            status,
            PlanRevisionStatus::Superseded | PlanRevisionStatus::Rejected
        )
    {
        return Err(refusal(
            ErrorCode::IllegalTransition,
            key.as_str(),
            format!("{key} is {}, so it cannot be approved", status.as_str()),
            "submit a new PlanRevision with eawf plan submit",
        )
        .into());
    }
    let approved = effect::asked(index, key).filter(|(_, question)| {
        question.status == QuestionStatus::Sealed
            && question.outcome() == Some(OptionEffect::Approve)
    });
    let Some((opened, question)) = approved else {
        return Err(unapproved(index, key).into());
    };
    let left = match plan {
        Some((_, PlanRevisionStatus::Validated)) => {
            Some(match effect::approved(index, project, key, runs) {
                Ok(()) => format!("{key} is not applied yet: run eawf plan apply {key}"),
                Err(Stop::Refused(errors)) => {
                    let causes: Vec<String> = errors
                        .iter()
                        .map(|error| format!("{}; {}", error.message, error.remediation))
                        .collect();
                    format!(
                        "{key} is not applied and cannot be now: {}",
                        causes.join("; ")
                    )
                }
                Err(stop) => return Err(stop),
            })
        }
        _ => None,
    };
    // The set holds one question, so its last record is the answer's.
    index
        .answered(&opened.request.idempotency_key, runs)
        .map(|(_, receipt)| (receipt.clone(), opened.set.key.clone(), left))
        .ok_or_else(|| Stop::Internal(format!("the answer to {} left no receipt", question.key)))
}

/// Applies a plan the operator approved, or answers the receipt of its
/// apply when that happened.
fn apply(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "planning.plan_revision.apply";
        let (request, _) =
            stamped::<ApplyPlanParams>(operation, call.params, |r| &r.idempotency_key)?;
        let applied = async {
            let state = repo_for(&call.hub, &request.cwd).await?;
            let alone = state.mutating().await;
            let (receipt, replayed) =
                effect::apply_plan(&call.hub, &state, &alone, &request.key).await?;
            let question = state.read(|index| {
                effect::asked(index, &request.key).map(|(opened, _)| opened.set.key.clone())
            });
            Ok::<_, Stop>((receipt, replayed, question))
        };
        match applied.await {
            Ok((receipt, replayed, question)) => envelope(
                operation,
                receipt.revision_before,
                receipt.revision_after,
                &MutationResult {
                    receipt: Some(receipt),
                    replayed,
                    dry_run: false,
                    question,
                },
                Vec::new(),
            ),
            Err(stop) => refused(operation, stop),
        }
    })
}

/// The refusal of the plan `key`, which no sealed answer approves:
/// `identity_not_found` for a key that no plan holds, else
/// `protected_approval_required`, which names its plan question and what
/// comes next.
pub(crate) fn unapproved(index: &Index, key: &PlanRevisionKey) -> Refusal {
    let imported = || index.entity("plan_revision", key.as_str()).is_some();
    if index.plan(key.as_str()).is_none() && !imported() {
        return refusal(
            ErrorCode::IdentityNotFound,
            key.as_str(),
            format!("no PlanRevision {key} in this repository"),
            "list the keys with eawf plan list",
        );
    }
    let Some((_, question)) = effect::asked(index, key) else {
        return refusal(
            ErrorCode::ProtectedApprovalRequired,
            key.as_str(),
            format!("{key} needs the operator's sealed plan approval and has no plan question"),
            "submit the plan with eawf plan submit, which opens its question",
        );
    };
    let asked = &question.key;
    let next = || {
        let plan = index.plan(key.as_str());
        let parent = plan.map_or(key, |(proposal, _)| next_parent(index, proposal));
        format!("submit a new PlanRevision that names {parent} as its parent")
    };
    let (message, remediation) = match (question.status, question.outcome()) {
        (QuestionStatus::Waiting, _) => (
            format!("{key} is approved only by the operator's answer to {asked}"),
            format!("the operator answers it with eawf question reply {asked} --pick approve"),
        ),
        (_, Some(OptionEffect::Revise)) => (
            format!("the operator asked for changes to {key} in {asked}"),
            next(),
        ),
        (_, Some(OptionEffect::Reject)) => (
            format!("the operator cancelled {key} in {asked}"),
            "submit the plan again under a free key, without a parent".to_owned(),
        ),
        (_, Some(OptionEffect::Approve | OptionEffect::Choose) | None) => (
            format!("{asked}, the plan question of {key}, was withdrawn without an answer"),
            "submit the plan again under a free key, unless another one took its place".to_owned(),
        ),
    };
    refusal(
        ErrorCode::ProtectedApprovalRequired,
        key.as_str(),
        message,
        &remediation,
    )
}
