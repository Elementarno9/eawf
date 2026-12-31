//! The lifecycle mutations of the `domain` operations, and the one path
//! every mutation of a repository takes.
//!
//! A mutation resolves the repository its request's `cwd` lies in, takes
//! the repository's mutation guard, answers a replay from the index,
//! decides on the index, writes one record through the repository's writer
//! and answers from the receipt the index filed for the record. The first
//! answer and every replay are built from the same receipt, so a replay
//! answers the same result. A refusal writes nothing.

use super::{Call, Method, Reply, params, result};
use crate::idempotency::{prior, stamp};
use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded};
use crate::jsonrpc::RpcError;
use crate::registry::{Refusal, Refused};
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::server::Hub;
use eawf_model::domain::{
    BatchCreateDoc, CreateRequest, EditFields, EditRequest, EditTarget, MilestoneCreateDoc,
    MutationResult, Receipt, RecordAppendRequest, RecordEvidenceAnswer, RecordEvidenceParams,
    RunCreateDoc, TaskCreateDoc, TrackCreateDoc, hidden,
};
use eawf_model::error::{DomainError, ErrorCode, OkStatus, RefusedStatus};
use eawf_model::keys::{MilestoneKey, ProjectCode};
use eawf_model::kind::DeclaredKind;
use eawf_model::repo_ops::DomainEnvelope;
use eawf_model::rows::{BatchRow, MilestoneRow, StoredMilestoneStatus, TaskRow, TrackRow};
use eawf_model::run::{RunBinding, RunRecord};
use eawf_model::status::{
    Actor, BatchStatus, EntityRef, EntityStatus, GuardContext, Lifecycle as _, MilestoneStatus,
    RunStatus, TaskStatus, TrackStatus, TransitionOutcome, TransitionRequest, check_transition,
};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{
    Body, EntityCreated, EntityEdit, EntityEdited, EntityRow, EntityStatusSet, EvidenceRecorded,
    MilestoneEdit, Moved, RecordAppended, RequestStamp, RunStatusSet, StatusMove, TaskStatusSet,
    TrackEdit,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "domain.batch.create",
        handler: create_batch,
    },
    Method {
        name: "domain.edit",
        handler: edit,
    },
    Method {
        name: "domain.milestone.create",
        handler: create_milestone,
    },
    Method {
        name: "domain.record.append",
        handler: record_append,
    },
    Method {
        name: "domain.repository.create",
        handler: create_repository,
    },
    Method {
        name: "domain.run.create",
        handler: create_run,
    },
    Method {
        name: "domain.task.create",
        handler: create_task,
    },
    Method {
        name: "domain.track.create",
        handler: create_track,
    },
    Method {
        name: "domain.transition.apply",
        handler: transition,
    },
    Method {
        name: "runtime.delivery.record_evidence",
        handler: record_evidence,
    },
];

/// The most characters the title of a created Batch holds.
const TITLE_MAX: usize = 72;

/// The actor of a record whose request names none: the hub writes it for
/// the client.
const HUB_ACTOR: &str = "hub";

/// Why a mutation wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Domain rules refused it; answered with every refusal in `errors[]`.
    Refused(Vec<DomainError>),
    /// A file or a program failed; answered as the internal error.
    Internal(String),
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Domain(error) => Self::Refused(vec![error]),
            Refusal::Internal(message) => Self::Internal(message),
        }
    }
}

/// Runs one mutation of the repository `cwd` lies in and answers it: the
/// envelope of the receipt, or a result with `status: "refused"`.
///
/// `decide` reads the index under the repository's mutation guard and
/// returns the record to write; it runs only when no mutation committed
/// under the key of `request` yet.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when git or `owner.json` fails while the
/// repository is resolved, and when a blocking read panicked.
pub(crate) async fn mutate<D, E>(
    hub: &Arc<Hub>,
    cwd: &Path,
    actor: &str,
    request: RequestStamp,
    decide: D,
) -> Result<Value, RpcError>
where
    D: FnOnce(&Index, &ProjectCode, RunsLoaded) -> Result<Body, E> + Send + 'static,
    E: Into<Stop>,
{
    let operation = request.operation.clone();
    let outcome = commit(hub, cwd, actor, request, decide).await;
    match outcome {
        Ok((receipt, replayed)) => committed(&operation, receipt, replayed),
        Err(stop) => refused(&operation, stop),
    }
}

/// What a mutation found under its guard.
enum Decided {
    /// A mutation under the request's key committed this receipt.
    Replay(Receipt),
    /// The record to write.
    Write(Body),
}

/// The steps of [`mutate`]: the receipt and whether it is a replay.
pub(crate) async fn commit<D, E>(
    hub: &Arc<Hub>,
    cwd: &Path,
    actor: &str,
    request: RequestStamp,
    decide: D,
) -> Result<(Receipt, bool), Stop>
where
    D: FnOnce(&Index, &ProjectCode, RunsLoaded) -> Result<Body, E> + Send + 'static,
    E: Into<Stop>,
{
    let state = repo_for(hub, cwd).await?;
    let alone = state.mutating().await;
    // A replay may be of a Run move and a decision may read a Run, so
    // every mutation takes the run stream first.
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    let key = request.idempotency_key.clone();
    let reader = Arc::clone(&state);
    let decided = tokio::task::spawn_blocking(move || -> Result<Decided, Stop> {
        reader.read(|index| match prior(index, &request, runs)? {
            Some(receipt) => Ok(Decided::Replay(receipt)),
            None => decide(index, reader.project(), runs)
                .map(Decided::Write)
                .map_err(Into::into),
        })
    })
    .await
    .map_err(|error| Stop::Internal(error.to_string()))??;
    let body = match decided {
        Decided::Replay(receipt) => return Ok((receipt, true)),
        Decided::Write(body) => body,
    };
    let acknowledgement = state
        .submit(NewRecord {
            actor: actor.to_owned(),
            body,
        })
        .map_err(|error| store_refusal(&state, &error))?;
    acknowledgement
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    state
        .read(|index| {
            index
                .answered(&key, runs)
                .map(|(_, receipt)| receipt.clone())
        })
        .map(|receipt| (receipt, false))
        .ok_or_else(|| Stop::Internal(format!("no receipt was filed under key {key}")))
}

/// The refusal of a store failure while a mutation of `state` was written:
/// a typed refusal with the store's code, never an internal error.
pub(crate) fn store_refusal(state: &RepoState, error: &StoreError) -> Refusal {
    Refusal::Domain(DomainError {
        code: error.code(),
        message: error.to_string(),
        entity_ref: Some(state.project().to_string()),
        guard: None,
        remediation: if matches!(error, StoreError::Busy { .. }) {
            "retry once the writer has drained its queue".to_owned()
        } else {
            "nothing was written; retry, and run eawf doctor if it fails again".to_owned()
        },
    })
}

/// Answers the envelope of `receipt`.
fn committed(operation: &str, receipt: Receipt, replayed: bool) -> Result<Value, RpcError> {
    let (before, after) = (receipt.revision_before, receipt.revision_after);
    envelope(
        operation,
        before,
        after,
        &MutationResult {
            receipt: Some(receipt),
            replayed,
            dry_run: false,
            question: None,
        },
        Vec::new(),
    )
}

/// Answers an ok envelope carrying `outcome` as its result.
pub(crate) fn envelope(
    operation: &str,
    revision_before: Option<u64>,
    revision_after: Option<u64>,
    outcome: &MutationResult,
    warnings: Vec<String>,
) -> Result<Value, RpcError> {
    result(&DomainEnvelope {
        status: OkStatus::Ok,
        operation: operation.to_owned(),
        revision_before,
        revision_after,
        result: Some(result(outcome)?),
        warnings,
        errors: Vec::new(),
        links: BTreeMap::new(),
    })
}

/// Answers `stop`: a result with `status: "refused"` listing every domain
/// refusal, the internal error otherwise.
pub(crate) fn refused(operation: &str, stop: impl Into<Stop>) -> Result<Value, RpcError> {
    match stop.into() {
        Stop::Refused(errors) => result(&Refused {
            status: RefusedStatus::Refused,
            operation: operation.to_owned(),
            errors,
        }),
        Stop::Internal(message) => Err(RpcError::Internal(message)),
    }
}

/// A domain refusal of `code` about `entity_ref`.
pub(crate) fn refusal(
    code: ErrorCode,
    entity_ref: &str,
    message: String,
    remediation: &str,
) -> Refusal {
    Refusal::Domain(DomainError {
        code,
        message,
        entity_ref: Some(entity_ref.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
    })
}

/// Refuses a stale `expected` revision of an entity whose revision is
/// `actual`, `None` while it does not exist.
pub(crate) fn expect_revision(
    entity_ref: &str,
    expected: u64,
    actual: Option<u64>,
) -> Result<(), Refusal> {
    if expected == actual.unwrap_or(0) {
        return Ok(());
    }
    Err(refusal(
        ErrorCode::RevisionConflict,
        entity_ref,
        match actual {
            Some(actual) => format!("{entity_ref} is at revision {actual}, not {expected}"),
            None => format!("{entity_ref} does not exist, so its revision is 0, not {expected}"),
        },
        "read the entity again and retry with its current revision",
    ))
}

/// Reads `params` as `T` and stamps it for `operation`; the digest covers
/// the request as read, so two spellings of one request, such as an
/// absent optional field and an explicit `null`, are one request.
///
/// # Errors
///
/// Returns [`RpcError::InvalidParams`] when `params` fail `T` or the key
/// `key` picks is outside its bounds.
pub(crate) fn stamped<T: DeserializeOwned + Serialize>(
    operation: &str,
    params: Value,
    key: impl FnOnce(&T) -> &str,
) -> Result<(T, RequestStamp), RpcError> {
    let request: T = super::params(params)?;
    let stamp = stamp(operation, key(&request), &result(&request)?)?;
    Ok((request, stamp))
}

// ---------------------------------------------------------------------
// domain.transition.apply

/// Moves one entity along an edge of its lifecycle.
fn transition(call: Call) -> Reply {
    Box::pin(async move {
        let request: TransitionRequest = params(call.params)?;
        apply_transition(&call.hub, request, Actor::Session).await
    })
}

/// Applies `request` to the repository its `cwd` lies in, sent by `actor`: a
/// session through the `domain.transition.apply` operation, the hub in one
/// of its own steps.
/// The edge, its taker and its guards are judged by the one transition
/// check whoever sends it.
///
/// Returns the envelope of the move, or a refusal: `identity_not_found`
/// for an entity no record names, `revision_conflict` for a stale
/// `expected_revision`, `illegal_transition` for a pair with no edge,
/// `transition_guard_failed` for an edge the sender may not take or whose
/// guard fails, `protected_approval_required` for the cancel of an ACTIVE
/// Milestone, which needs the sealed answer to its cancel question, and
/// `schema_validation_failed` for a Milestone status that is derived and
/// never stored.
///
/// # Errors
///
/// Returns [`RpcError::InvalidParams`] for an idempotency key outside its
/// bounds, and the errors of the mutation path.
pub async fn apply_transition(
    hub: &Arc<Hub>,
    request: TransitionRequest,
    actor: Actor,
) -> Result<Value, RpcError> {
    let operation = "domain.transition.apply";
    let stamp = stamp(operation, &request.idempotency_key, &result(&request)?)?;
    let cwd = request.cwd.clone();
    mutate(
        hub,
        &cwd,
        HUB_ACTOR,
        stamp.clone(),
        move |index, _, runs| decide_transition(index, runs, &request, actor, stamp),
    )
    .await
}

fn decide_transition(
    index: &Index,
    runs: RunsLoaded,
    request: &TransitionRequest,
    actor: Actor,
    stamp: RequestStamp,
) -> Result<Body, Refusal> {
    let (kind, key) = EntityKind::of(&request.entity);
    let revision = index
        .revision(kind, &key, runs)
        .ok_or_else(|| not_found(&key))?;
    expect_revision(&key, request.expected_revision, Some(revision))?;
    let from = match index.status(&request.entity, runs) {
        Some(CurrentStatus::Known(status)) => status,
        Some(CurrentStatus::Legacy(raw)) => {
            return Err(refusal(
                ErrorCode::IllegalTransition,
                &key,
                format!("{key} has the legacy status {raw}, which no edge leaves"),
                "",
            ));
        }
        None => {
            return Err(refusal(
                ErrorCode::IllegalTransition,
                &key,
                format!("{key} has no status, so no edge leaves it"),
                "",
            ));
        }
    };
    // Each guard reads only the facts of its own entity's kind.
    let context = match &request.entity {
        EntityRef::Track(track) => GuardContext {
            track_milestones: index.track_milestones(track.as_str()),
            plan_revision: None,
        },
        EntityRef::Milestone(milestone) => GuardContext {
            track_milestones: Vec::new(),
            plan_revision: index.milestone_plan(milestone.as_str()),
        },
        EntityRef::Batch(_) | EntityRef::Task(_) | EntityRef::Run(_) => GuardContext::default(),
    };
    let to = match check_transition(from, request.to, actor, &context) {
        Ok(TransitionOutcome::Move(to)) => to,
        Ok(TransitionOutcome::FileCancelQuestion) => {
            return Err(refusal(
                ErrorCode::ProtectedApprovalRequired,
                &key,
                format!(
                    "cancelling {key} needs the operator's sealed answer to its cancel question"
                ),
                "answer the cancel question of the Milestone; nothing was moved",
            ));
        }
        Err(refused) => {
            return Err(Refusal::Domain(DomainError {
                code: refused.code(),
                message: format!("{key}: {refused}"),
                entity_ref: Some(key),
                guard: refused.guard().map(str::to_owned),
                remediation: String::new(),
            }));
        }
    };
    if to == EntityStatus::Task(TaskStatus::Dropped)
        && let Some(EntityRow::Task(row)) = index.row(EntityKind::Task, &key)
        && let Some(batch) = &row.batch
    {
        return Err(refusal(
            ErrorCode::TransitionGuardFailed,
            &key,
            format!("{key} is a Task of {batch}, and only a plan drops a Task that has a Batch"),
            &format!(
                "send a child plan that drops it with eawf plan submit; a plan drops a PLANNED Task, so first run eawf task edit {key} --to PLANNED"
            ),
        ));
    }
    status_record(&request.entity, from, to, stamp)
}

/// The record that moves `entity` from `from` to `to`, two statuses of its
/// kind the transition check paired: the entity's own status record for a
/// Task or a Run, `entity.status` for the kinds that have none.
fn status_record(
    entity: &EntityRef,
    from: EntityStatus,
    to: EntityStatus,
    request: RequestStamp,
) -> Result<Body, Refusal> {
    let moved = match (entity, from, to) {
        (EntityRef::Task(key), EntityStatus::Task(_), EntityStatus::Task(status)) => {
            return Ok(Body::TaskStatus(TaskStatusSet {
                task: key.clone(),
                status,
                request: Some(request),
            }));
        }
        (EntityRef::Run(key), EntityStatus::Run(_), EntityStatus::Run(status)) => {
            return Ok(Body::RunStatus(RunStatusSet::moved(
                key.clone(),
                status,
                Some(request),
            )));
        }
        (EntityRef::Track(key), EntityStatus::Track(from), EntityStatus::Track(to)) => {
            StatusMove::Track(Moved {
                key: key.clone(),
                from,
                to,
            })
        }
        (EntityRef::Milestone(key), EntityStatus::Milestone(from), EntityStatus::Milestone(to)) => {
            StatusMove::Milestone(Moved {
                key: key.clone(),
                from: stored(key, from)?,
                to: stored(key, to)?,
            })
        }
        (EntityRef::Batch(key), EntityStatus::Batch(from), EntityStatus::Batch(to)) => {
            StatusMove::Batch(Moved {
                key: key.clone(),
                from,
                to,
            })
        }
        _ => {
            return Err(Refusal::Internal(format!(
                "the transition check paired statuses of another kind with {entity:?}"
            )));
        }
    };
    Ok(Body::EntityStatus(EntityStatusSet {
        request,
        entity: moved,
    }))
}

/// A Milestone status the store may write; ACCEPTED and RELEASED are
/// derived from git and the hosting service, so no record moves a
/// Milestone there.
fn stored(key: &MilestoneKey, status: MilestoneStatus) -> Result<StoredMilestoneStatus, Refusal> {
    StoredMilestoneStatus::try_from(status).map_err(|derived| {
        refusal(
            ErrorCode::SchemaValidationFailed,
            key.as_str(),
            format!("{key}: {derived}"),
            "the status follows from git and the hosting service once the step happens",
        )
    })
}

/// The refusal of a key that names nothing in the repository.
pub(crate) fn not_found(key: &str) -> Refusal {
    refusal(
        ErrorCode::IdentityNotFound,
        key,
        format!("{key} does not exist in this repository"),
        "check the key with eawf status",
    )
}

// ---------------------------------------------------------------------
// domain.edit

/// Sets fields of a Milestone or a Track.
fn edit(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "domain.edit";
        let (request, stamp) =
            stamped::<EditRequest>(operation, call.params, |r| &r.idempotency_key)?;
        let change = edit_change(&request)?;
        let cwd = request.cwd.clone();
        mutate(
            &call.hub,
            &cwd,
            HUB_ACTOR,
            stamp.clone(),
            move |index, _, runs| -> Result<Body, Refusal> {
                let (kind, key) = match &change {
                    EntityEdit::Milestone(set) => (EntityKind::Milestone, set.key.to_string()),
                    EntityEdit::Track(set) => (EntityKind::Track, set.key.to_string()),
                };
                let revision = index
                    .revision(kind, &key, runs)
                    .ok_or_else(|| not_found(&key))?;
                expect_revision(&key, request.expected_revision, Some(revision))?;
                Ok(Body::EntityEdited(EntityEdited {
                    request: stamp,
                    edit: change,
                }))
            },
        )
        .await
    })
}

/// The edit `request` asks for, its fields checked against its kind.
fn edit_change(request: &EditRequest) -> Result<EntityEdit, RpcError> {
    let EditFields {
        title,
        description,
        name,
    } = request.set.clone();
    match &request.entity {
        EditTarget::Milestone(key)
            if name.is_none() && (title.is_some() || description.is_some()) =>
        {
            Ok(EntityEdit::Milestone(MilestoneEdit {
                key: key.clone(),
                title,
                description,
            }))
        }
        EditTarget::Track(key) if title.is_none() && description.is_none() => match name {
            Some(name) => Ok(EntityEdit::Track(TrackEdit {
                key: key.clone(),
                name,
            })),
            None => Err(RpcError::InvalidParams(
                "set: a Track edit sets name".to_owned(),
            )),
        },
        EditTarget::Milestone(_) => Err(RpcError::InvalidParams(
            "set: a Milestone edit sets title or description, and no name".to_owned(),
        )),
        EditTarget::Track(_) => Err(RpcError::InvalidParams(
            "set: a Track edit sets only name".to_owned(),
        )),
    }
}

// ---------------------------------------------------------------------
// domain.*.create

fn create_track(call: Call) -> Reply {
    Box::pin(create(
        call,
        "domain.track.create",
        |spec: TrackCreateDoc| {
            Ok((
                EntityRef::Track(spec.key.clone()),
                Vec::new(),
                EntityRow::Track(TrackRow {
                    key: spec.key,
                    name: spec.name,
                    status: TrackStatus::Active,
                }),
            ))
        },
    ))
}

fn create_milestone(call: Call) -> Reply {
    Box::pin(create(
        call,
        "domain.milestone.create",
        |spec: MilestoneCreateDoc| {
            Ok((
                EntityRef::Milestone(spec.key.clone()),
                vec![EntityRef::Track(spec.track.clone())],
                EntityRow::Milestone(MilestoneRow {
                    key: spec.key,
                    track: spec.track,
                    title: spec.title,
                    description: spec.description,
                    status: StoredMilestoneStatus::try_from(MilestoneStatus::Planned)
                        .map_err(|derived| Refusal::Internal(derived.to_string()))?,
                    branch: None,
                    base: None,
                }),
            ))
        },
    ))
}

fn create_batch(call: Call) -> Reply {
    Box::pin(create(
        call,
        "domain.batch.create",
        |spec: BatchCreateDoc| {
            if let Some(problem) = spec.title.as_deref().and_then(title_problem) {
                return Err(refusal(
                    ErrorCode::SchemaValidationFailed,
                    spec.key.as_str(),
                    format!("the title of {} {problem}", spec.key),
                    "give a title of one line, or leave it out",
                ));
            }
            Ok((
                EntityRef::Batch(spec.key.clone()),
                vec![EntityRef::Milestone(spec.milestone.clone())],
                EntityRow::Batch(BatchRow {
                    key: spec.key,
                    milestone: spec.milestone,
                    status: BatchStatus::Planned,
                    title: spec.title,
                }),
            ))
        },
    ))
}

fn create_task(call: Call) -> Reply {
    Box::pin(create(call, "domain.task.create", |spec: TaskCreateDoc| {
        let kind = DeclaredKind::resolve(&spec.key, spec.kind.as_deref(), None)
            .map_err(Refusal::Domain)?;
        if let Some(criterion) = spec.criteria.iter().find(|c| !c.gate_ids.is_empty()) {
            return Err(refusal(
                ErrorCode::SchemaValidationFailed,
                spec.key.as_str(),
                format!(
                    "{}: criterion {} names a gate, and a created Task declares none",
                    spec.key,
                    criterion.id.as_str()
                ),
                "leave gate_ids out, or declare the gates in a plan",
            ));
        }
        Ok((
            EntityRef::Task(spec.key.clone()),
            Vec::new(),
            EntityRow::Task(Box::new(TaskRow {
                key: spec.key,
                title: spec.title,
                kind,
                intent: spec.intent,
                criteria: spec.criteria,
                write_claims: spec.write_claims,
                effort_bucket: spec.effort_bucket,
                batch: None,
                depends_on: Vec::new(),
                gates: Vec::new(),
                exclusive: false,
                status: TaskStatus::Draft,
            })),
        ))
    }))
}

fn create_run(call: Call) -> Reply {
    Box::pin(create(call, "domain.run.create", |spec: RunCreateDoc| {
        let binding = match (spec.task_key, spec.job_key) {
            (Some(task), Some(job)) => {
                return Err(refusal(
                    ErrorCode::SchemaValidationFailed,
                    spec.key.as_str(),
                    format!(
                        "{}: a Run binds to Task {task} or to job {job}, not both",
                        spec.key
                    ),
                    "send task_key or job_key",
                ));
            }
            (Some(task), None) => RunBinding::Task(task),
            (None, Some(job)) => RunBinding::Job(job),
            (None, None) => RunBinding::Helper,
        };
        let mut parents = Vec::new();
        if let RunBinding::Task(task) = &binding {
            parents.push(EntityRef::Task(task.clone()));
        }
        if let Some(retried) = &spec.retry_of {
            parents.push(EntityRef::Run(retried.clone()));
        }
        Ok((
            EntityRef::Run(spec.key.clone()),
            parents,
            EntityRow::Run(RunRecord {
                key: spec.key,
                binding,
                status: RunStatus::Queued,
                exit_class: None,
                salvaged: false,
                retry_of: spec.retry_of,
                interrupted_cause: None,
                worktree_disposition: None,
            }),
        ))
    }))
}

/// Refuses every repository create: a repository is an entry of the hub
/// registry, which `repo.add` and `repo.init` write, and no store entity.
fn create_repository(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "domain.repository.create";
        let (request, _) =
            stamped::<CreateRequest>(operation, call.params, |r| &r.idempotency_key)?;
        refused(
            operation,
            refusal(
                ErrorCode::IdentityKindMismatch,
                &request.urn.to_string(),
                "a repository is an entry of the hub registry, not an entity of a repository's store"
                    .to_owned(),
                "run eawf repo add <main checkout>",
            ),
        )
    })
}

/// What a create document builds: the entity, the entities it names that
/// must exist, and its row.
type Built = (EntityRef, Vec<EntityRef>, EntityRow);

/// Admits one entity from the create document of `operation`, which
/// `build` reads as `S`.
async fn create<S, B>(call: Call, operation: &'static str, build: B) -> Result<Value, RpcError>
where
    S: DeserializeOwned + Send + 'static,
    B: FnOnce(S) -> Result<Built, Refusal> + Send + 'static,
{
    let (request, stamp) =
        stamped::<CreateRequest>(operation, call.params, |r| &r.idempotency_key)?;
    let cwd = request.cwd.clone();
    let actor = request.actor.clone();
    mutate(
        &call.hub,
        &cwd,
        &actor,
        stamp.clone(),
        move |index, project, runs| -> Result<Body, Refusal> {
            let spec: S = serde_json::from_value(request.spec.clone()).map_err(|error| {
                refusal(
                    ErrorCode::SchemaValidationFailed,
                    &request.urn.to_string(),
                    format!("spec is not a valid {operation} document: {error}"),
                    "correct the named field and retry",
                )
            })?;
            let (entity, parents, row) = build(spec)?;
            let (kind, key) = EntityKind::of(&entity);
            let urn = entity_urn(project, &entity)
                .map_err(|error| refusal(error.code(), &key, error.to_string(), ""))?;
            if urn != request.urn {
                return Err(refusal(
                    ErrorCode::SchemaValidationFailed,
                    &key,
                    format!(
                        "urn {} does not address {urn}, the key its spec names",
                        request.urn
                    ),
                    "send the URN of the spec's key in this repository",
                ));
            }
            expect_revision(
                &key,
                request.expected_revision,
                index.revision(kind, &key, runs),
            )?;
            for parent in &parents {
                let (parent_kind, parent_key) = EntityKind::of(parent);
                if index.revision(parent_kind, &parent_key, runs).is_none() {
                    return Err(not_found(&parent_key));
                }
                if kind == EntityKind::Batch {
                    takes_batches(index, parent, &parent_key, runs)?;
                }
            }
            Ok(Body::EntityCreated(EntityCreated {
                request: stamp,
                entity: row,
            }))
        },
    )
    .await
}

/// What is wrong with `title` as the title of a created Batch, as the end of
/// a sentence; `None` for a good one.
fn title_problem(title: &str) -> Option<String> {
    if title.trim().is_empty() {
        Some("is blank".to_owned())
    } else if title.chars().count() > TITLE_MAX {
        Some(format!("is longer than {TITLE_MAX} characters"))
    } else if title.chars().any(hidden) {
        Some("holds a control, bidirectional or invisible character".to_owned())
    } else {
        None
    }
}

/// Accepts the Milestone `milestone`, whose key is `key`, as the parent of a
/// new Batch while it is PLANNED or ACTIVE.
///
/// # Errors
///
/// Refuses with `transition_guard_failed` a Milestone in any other status.
fn takes_batches(
    index: &Index,
    milestone: &EntityRef,
    key: &str,
    runs: RunsLoaded,
) -> Result<(), Refusal> {
    let is = match index.status(milestone, runs) {
        Some(CurrentStatus::Known(EntityStatus::Milestone(
            MilestoneStatus::Planned | MilestoneStatus::Active,
        ))) => return Ok(()),
        Some(CurrentStatus::Known(EntityStatus::Milestone(status))) => {
            format!("is {}", status.as_str())
        }
        Some(CurrentStatus::Legacy(raw)) => format!("is {raw}"),
        Some(CurrentStatus::Known(_)) | None => "has no status".to_owned(),
    };
    Err(refusal(
        ErrorCode::TransitionGuardFailed,
        key,
        format!("{key} {is}, and only a PLANNED or ACTIVE Milestone takes a new Batch"),
        "name a PLANNED or ACTIVE Milestone; eawf milestone list shows them",
    ))
}

/// The URN of `entity` in the repository `project`, in its collapsed form.
fn entity_urn(project: &ProjectCode, entity: &EntityRef) -> Result<Urn, eawf_model::urn::UrnError> {
    let key = match entity {
        EntityRef::Track(key) => EntityKey::Track(key.clone()),
        EntityRef::Milestone(key) => EntityKey::Milestone(key.clone()),
        EntityRef::Batch(key) => EntityKey::Batch(key.clone()),
        EntityRef::Task(key) => EntityKey::Task(key.clone()),
        EntityRef::Run(key) => EntityKey::Run(key.clone()),
    };
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key,
    })
}

/// The entity `urn` addresses in the repository `project`: the key its
/// canonical spelling ends with, read as each kind in turn, kept when the
/// URN built for it is `urn`. `None` for a URN of no entity of this
/// repository.
pub(crate) fn subject_of(project: &ProjectCode, urn: &Urn) -> Option<EntityRef> {
    let canonical = urn.to_string();
    let key = canonical.rsplit('/').next()?;
    let candidates = [
        key.parse().ok().map(EntityRef::Track),
        key.parse().ok().map(EntityRef::Milestone),
        key.parse().ok().map(EntityRef::Batch),
        key.parse().ok().map(EntityRef::Task),
        key.parse().ok().map(EntityRef::Run),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|entity| entity_urn(project, entity).is_ok_and(|built| built == *urn))
}

// ---------------------------------------------------------------------
// domain.record.append

/// Files an audit, Decision or artifact record.
fn record_append(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "domain.record.append";
        let (request, stamp) =
            stamped::<RecordAppendRequest>(operation, call.params, |r| &r.idempotency_key)?;
        let cwd = request.cwd.clone();
        mutate(
            &call.hub,
            &cwd,
            HUB_ACTOR,
            stamp.clone(),
            move |_, _, _| -> Result<Body, Refusal> {
                Ok(Body::RecordAppended(RecordAppended {
                    request: stamp,
                    kind: request.kind,
                    record: Value::Object(request.record),
                }))
            },
        )
        .await
    })
}

// ---------------------------------------------------------------------
// runtime.delivery.record_evidence

/// Files one evidence row about an entity.
fn record_evidence(call: Call) -> Reply {
    Box::pin(async move {
        let operation = "runtime.delivery.record_evidence";
        let (request, stamp) =
            stamped::<RecordEvidenceParams>(operation, call.params, |r| &r.idempotency_key)?;
        if request.summary.trim().is_empty() {
            return Err(RpcError::InvalidParams("summary is empty".to_owned()));
        }
        let cwd = request.cwd.clone();
        let actor = request.actor.clone();
        let outcome = commit(
            &call.hub,
            &cwd,
            &actor,
            stamp.clone(),
            move |index, project, runs| -> Result<Body, Refusal> {
                let subject = subject_of(project, &request.urn)
                    .ok_or_else(|| not_found(&request.urn.to_string()))?;
                let (kind, key) = EntityKind::of(&subject);
                let revision = index
                    .revision(kind, &key, runs)
                    .ok_or_else(|| not_found(&key))?;
                if let Some(expected) = request.expected_revision {
                    expect_revision(&key, expected, Some(revision))?;
                }
                Ok(Body::EvidenceRecorded(EvidenceRecorded {
                    request: stamp,
                    subject: request.urn,
                    kind: request.kind,
                    summary: request.summary,
                }))
            },
        )
        .await;
        match outcome {
            Ok((receipt, replayed)) => result(&RecordEvidenceAnswer {
                evidence_ref: receipt.entity_ref,
                created: !replayed,
            }),
            Err(refusal) => refused(operation, refusal),
        }
    })
}
