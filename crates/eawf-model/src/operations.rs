//! The frozen index of the hub operations: every operation the hub serves,
//! with its request and result type names, whether it mutates, and how a
//! retried request is recognised. An operation added, removed or renamed
//! here changes the protocol, so the index is checked against the frozen
//! list and dumped beside the schemas as `schemas/operations.json`.
//!
//! Request and result types are named by string, because most of them are
//! defined only with the operation that uses them.

use serde_json::{Value, json};

/// How the hub recognises a retried request of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Idempotency {
    /// The request carries a required `idempotency_key`.
    KeyRequired,
    /// The request carries a required `idempotency_key` and the
    /// `expected_revision` of the record it changes.
    KeyRequiredRev,
    /// A host event: it fires once and the host retries nothing, so it
    /// carries no key.
    ExemptHostEvent,
    /// Local setup of the hub itself, which carries no key.
    ExemptLocalSetup,
    /// The request carries a host call id or a Run and input digest, and a
    /// repeat with the same values is a replay.
    NaturalKey,
    /// The operation does not mutate, so a retry changes nothing.
    None,
}

impl Idempotency {
    /// Returns the name of the class as `schemas/operations.json` spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KeyRequired => "key_required",
            Self::KeyRequiredRev => "key_required_rev",
            Self::ExemptHostEvent => "exempt_host_event",
            Self::ExemptLocalSetup => "exempt_local_setup",
            Self::NaturalKey => "natural_key",
            Self::None => "none",
        }
    }
}

/// One operation of the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operation {
    /// The JSON-RPC method name, such as `job.start`.
    pub name: &'static str,
    /// The name of the Rust request type.
    pub request_type: &'static str,
    /// The name of the Rust result type.
    pub result_type: &'static str,
    /// Whether the operation changes state.
    pub mutating: bool,
    /// How a retried request is recognised.
    pub idempotency: Idempotency,
}

const fn op(
    name: &'static str,
    request_type: &'static str,
    result_type: &'static str,
    mutating: bool,
    idempotency: Idempotency,
) -> Operation {
    Operation {
        name,
        request_type,
        result_type,
        mutating,
        idempotency,
    }
}

/// Every operation the hub serves, in name order.
#[rustfmt::skip]
pub const OPERATIONS: [Operation; 81] = [
    op("config.propose", "ConfigProposal", "ConfigProposeAnswer", true, Idempotency::KeyRequired),
    op("conformance.certify", "CertificationRequest", "CertifyStageResult", true, Idempotency::KeyRequired),
    op("daemon.ping", "PingParams", "PingResult", false, Idempotency::None),
    op("daemon.shutdown", "ShutdownParams", "ShutdownResult", true, Idempotency::KeyRequired),
    op("daemon.status", "StatusParams", "StatusResult", false, Idempotency::None),
    op("dispatch.next", "DispatchNextParams", "DispatchNext", false, Idempotency::None),
    op("doctor.apply_repair", "DoctorApplyParams", "RepairAnswer", true, Idempotency::KeyRequired),
    op("domain.batch.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.edit", "EditRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.milestone.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.milestone.purge", "MilestonePurgeRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.record.append", "RecordAppendRequest", "DomainEnvelope", true, Idempotency::KeyRequired),
    op("domain.repository.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.run.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.task.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.track.create", "CreateRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("domain.transition.apply", "TransitionRequest", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("egress.request", "EgressRequestParams", "GrantAnswer", true, Idempotency::NaturalKey),
    op("entity.list", "EntityListParams", "EntityListResult", false, Idempotency::None),
    op("entity.show", "EntityShowParams", "EntityShowResult", false, Idempotency::None),
    op("event.list", "ListParams", "ListResult", false, Idempotency::None),
    op("event.show", "ShowParams", "ShowResult", false, Idempotency::None),
    op("guard.judge", "GuardJudgeParams", "GuardVerdict", true, Idempotency::NaturalKey),
    op("host.event", "HostEvent", "HostEventAnswer", true, Idempotency::ExemptHostEvent),
    op("host.spawn.join", "SpawnJoinParams", "SpawnJoinAnswer", true, Idempotency::NaturalKey),
    op("host.spawn.prepare", "SpawnPrepareParams", "SpawnPrepareAnswer", true, Idempotency::NaturalKey),
    op("host.subagent.start", "HostSubagentStart", "HostSubagentAnswer", true, Idempotency::ExemptHostEvent),
    op("host.subagent.stop", "HostSubagentStop", "HostSubagentAnswer", true, Idempotency::ExemptHostEvent),
    op("hub.drain", "HubDrainParams", "HubDrainAnswer", true, Idempotency::ExemptLocalSetup),
    op("job.control", "JobControlParams", "JobControlAnswer", true, Idempotency::KeyRequired),
    op("job.start", "JobStartParams", "JobStartAnswer", true, Idempotency::KeyRequired),
    op("memory.apply", "MemoryChangeSet", "MemoryApplyAnswer", true, Idempotency::KeyRequired),
    op("memory.put", "MemoryPut", "MemoryNoteAnswer", true, Idempotency::KeyRequired),
    op("memory.review", "MemoryReviewParams", "MemoryReviewAnswer", true, Idempotency::KeyRequired),
    op("milestone.request", "MilestoneRequestParams", "MilestoneRequestAnswer", true, Idempotency::KeyRequired),
    op("operation.submit", "OperationSubmitParams", "OperationReply", true, Idempotency::KeyRequired),
    op("path.request", "PathRequestParams", "GrantAnswer", true, Idempotency::NaturalKey),
    op("planning.plan_revision.apply", "ApplyPlanParams", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("planning.plan_revision.approve", "ApprovePlanParams", "DomainEnvelope", true, Idempotency::KeyRequiredRev),
    op("planning.plan_revision.submit", "SubmitPlanParams", "DomainEnvelope", true, Idempotency::KeyRequired),
    op("projection.read", "RouteReadParams", "RouteProjection", false, Idempotency::None),
    op("projection.subscribe", "SubscribeParams", "SubscribeAck", false, Idempotency::None),
    op("question.answer", "QuestionAnswerParams", "QuestionAnswer", true, Idempotency::KeyRequired),
    op("question.open", "QuestionOpenParams", "QuestionOpenAnswer", true, Idempotency::KeyRequired),
    op("question.read", "QuestionReadParams", "QuestionView", false, Idempotency::None),
    op("reflect.start", "ReflectStartParams", "ReflectStartAnswer", true, Idempotency::KeyRequired),
    op("release.compute_readiness", "ComputeReadinessParams", "Readiness", false, Idempotency::None),
    op("release.observe_target", "ObserveTargetParams", "ReleaseObserveReply", true, Idempotency::KeyRequiredRev),
    op("release.publish", "PublishParams", "ReleaseStepReply", true, Idempotency::KeyRequiredRev),
    op("release.run", "ReleaseRunParams", "ReleaseRunAnswer", true, Idempotency::KeyRequiredRev),
    op("release.show", "ReleaseShowParams", "ReleaseView", false, Idempotency::None),
    op("repo.add", "RepoAddParams", "RepoEntry", true, Idempotency::KeyRequired),
    op("repo.handover", "RepoHandoverParams", "RepoHandoverAnswer", true, Idempotency::KeyRequired),
    op("repo.init", "RepoInitParams", "RepoInitAnswer", true, Idempotency::KeyRequired),
    op("repo.move", "RepoMoveParams", "RepoEntry", true, Idempotency::KeyRequired),
    op("repo.prune", "RepoPruneParams", "RepoPruneAnswer", true, Idempotency::KeyRequired),
    op("repo.remove", "RepoCodeParams", "RepoRemoveAnswer", true, Idempotency::KeyRequired),
    op("rules.check", "RuleCheckParams", "RuleCheckReport", false, Idempotency::None),
    op("rules.delete", "RuleDeleteParams", "RuleDeleteAnswer", true, Idempotency::KeyRequiredRev),
    op("rules.put", "RulePut", "RuleSaveAnswer", true, Idempotency::KeyRequiredRev),
    op("runtime.delivery.assemble", "DeliveryAssembleParams", "DeliveryIntegrateParams", true, Idempotency::KeyRequired),
    op("runtime.delivery.close_landed", "CloseLandedParams", "CloseLandedAnswer", true, Idempotency::KeyRequired),
    op("runtime.delivery.integrate", "DeliveryIntegrateParams", "DeliveryIntegrateAnswer", true, Idempotency::KeyRequiredRev),
    op("runtime.delivery.prove_task", "TaskProveParams", "TaskProveAnswer", true, Idempotency::KeyRequiredRev),
    op("runtime.delivery.rebind_rewritten", "RebindRewrittenParams", "RebindRewrittenAnswer", true, Idempotency::KeyRequired),
    op("runtime.delivery.rebind_squashed", "RebindSquashedParams", "RebindSquashedAnswer", true, Idempotency::KeyRequired),
    op("runtime.delivery.record_evidence", "RecordEvidenceParams", "RecordEvidenceAnswer", true, Idempotency::KeyRequiredRev),
    op("runtime.delivery.verify_batch", "BatchVerifyParams", "BatchVerifyAnswer", true, Idempotency::KeyRequired),
    op("runtime.dispatch.control.request", "DispatchControlParams", "DispatchControlReply", true, Idempotency::KeyRequired),
    op("runtime.dispatch.queue.read", "DispatchQueueRead", "DispatchQueueView", false, Idempotency::None),
    op("runtime.run.control.request", "RunControlParams", "RunControlAnswer", true, Idempotency::KeyRequired),
    op("runtime.run.retry", "RetryParams", "RetryAnswer", true, Idempotency::KeyRequired),
    op("runtime.run.stalls.read", "RunStallsRead", "RunStallsAnswer", false, Idempotency::None),
    op("runtime.run.usage.read", "RunUsageReadParams", "RunUsageView", false, Idempotency::None),
    op("runtime.spend.ceiling.read", "CeilingReadParams", "CostCeilingView", false, Idempotency::None),
    op("runtime.store.redact_content", "RedactContentParams", "RedactContentAnswer", true, Idempotency::KeyRequired),
    op("runtime.task.dispatch", "TaskDispatchParams", "TaskDispatchAnswer", true, Idempotency::KeyRequired),
    op("ship.open", "ShipOpenParams", "ShipOpenAnswer", true, Idempotency::KeyRequiredRev),
    op("store.upgrade", "RepoCodeParams", "StoreUpgradeAnswer", true, Idempotency::KeyRequired),
    op("workspace.add", "WorkspaceCreateParams", "WorkspaceResult", true, Idempotency::KeyRequired),
    op("workspace.member", "WorkspaceMembershipParams", "WorkspaceResult", true, Idempotency::KeyRequired),
];

/// Renders [`OPERATIONS`] as `schemas/operations.json` holds it: a JSON
/// array of one object per operation, in name order, pretty-printed with
/// every object's keys sorted and ending with a newline.
#[must_use]
pub fn render() -> String {
    let mut value = Value::Array(
        OPERATIONS
            .iter()
            .map(|operation| {
                json!({
                    "name": operation.name,
                    "request_type": operation.request_type,
                    "result_type": operation.result_type,
                    "mutating": operation.mutating,
                    "idempotency": operation.idempotency.as_str(),
                })
            })
            .collect(),
    );
    value.sort_all_objects();
    format!("{value:#}\n")
}
