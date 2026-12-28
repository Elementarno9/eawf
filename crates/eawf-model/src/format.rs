//! The store format this binary writes and the oldest it reads, and the
//! `format.lock` record that ties the schemas of the stored records to the
//! format they belong to. Every row refuses a field it does not declare, so
//! adding a field, even an optional one, is a format change: a reader of the
//! old format would refuse the new row.

use std::collections::BTreeMap;

use schemars::Schema;
use schemars::transform::{RecursiveTransform, Transform};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::schema::render;

/// The format every record this binary writes carries.
pub const FORMAT_WRITE: u32 = 2;

/// The oldest format this binary reads; format 1 is the 0.7.x layout, which
/// only the importer reads.
pub const FORMAT_READ_MIN: u32 = 2;

/// The schema names of the stored record types, whose schemas `format.lock`
/// hashes: every type a store file or log record holds.
pub const STORED_TYPES: [&str; 15] = [
    "BatchRow",
    "CriterionEvidence",
    "DecisionRow",
    "Finding",
    "JobRecord",
    "JobStep",
    "MilestoneRow",
    "PlanRevisionRow",
    "Question",
    "QuestionSet",
    "Resolution",
    "RunRecord",
    "Seal",
    "TaskRow",
    "TrackRow",
];

/// The schema names of the wire types: requests, answers, envelopes and the
/// domain error, which cross the API but are never stored, so changing one
/// is no format change. With [`STORED_TYPES`] they class every dumped type.
pub const WIRE_TYPES: [&str; 81] = [
    "AgentReport",
    "ApplyPlanParams",
    "ApprovePlanParams",
    "BatchCreateDoc",
    "CeilingReadParams",
    "CertificationRequest",
    "CertifyStageResult",
    "ConfigProposal",
    "ConfigProposeAnswer",
    "CostCeilingView",
    "CreateRequest",
    "DispatchQueueRead",
    "DispatchQueueView",
    "DomainError",
    "EditRequest",
    "EntityListParams",
    "EntityListResult",
    "EntityShowParams",
    "EntityShowResult",
    "EventPush",
    "HubDrainAnswer",
    "HubDrainParams",
    "HubToWorker",
    "JobControlAnswer",
    "JobControlParams",
    "JobRef",
    "JobStartAnswer",
    "JobStartParams",
    "MilestoneCreateDoc",
    "MutationResult",
    "ProjectionPatch",
    "QuestionAnswer",
    "QuestionAnswerParams",
    "QuestionOpenAnswer",
    "QuestionOpenParams",
    "QuestionReadParams",
    "QuestionView",
    "RecordAppendRequest",
    "RecordEvidenceAnswer",
    "RecordEvidenceParams",
    "RefusalEnvelope",
    "ReleaseShowParams",
    "ReleaseView",
    "RepoAddParams",
    "RepoCodeParams",
    "RepoHandoverAnswer",
    "RepoHandoverParams",
    "RepoInitAnswer",
    "RepoInitParams",
    "RepoMoveParams",
    "RepoPruneAnswer",
    "RepoPruneParams",
    "RepoRemoveAnswer",
    "RouteProjection",
    "RouteReadParams",
    "RunControlAnswer",
    "RunControlParams",
    "RunCreateDoc",
    "RunStallsAnswer",
    "RunStallsRead",
    "RunUsageReadParams",
    "RunUsageView",
    "SetupEnvelope",
    "ShutdownParams",
    "ShutdownResult",
    "StatusParams",
    "StatusResult",
    "StoreUpgradeAnswer",
    "SubmitPlanParams",
    "SubscribeAck",
    "SubscribeParams",
    "SuccessEnvelope",
    "TaskCreateDoc",
    "TaskDispatchAnswer",
    "TaskDispatchParams",
    "TrackCreateDoc",
    "TransitionRequest",
    "WorkerToHub",
    "WorkspaceCreateParams",
    "WorkspaceMembershipParams",
    "WorkspaceResult",
];

/// The content of `crates/eawf-model/format.lock`: the format the stored
/// record schemas belong to and the digest of those schemas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatLock {
    /// The store format the hashed stored record schemas belong to.
    pub format: u32,
    /// The lowercase hex SHA-256 of the stored record schemas, as
    /// [`row_schema_sha256`] computes it.
    pub schema_sha256: String,
}

/// Returns the lowercase hex SHA-256 over the stored record types of
/// `schemas`, in name order: for each, its name, a newline and its rendered
/// schema with every `description` removed. Entries of `schemas` that are
/// not in [`STORED_TYPES`] are left out. Descriptions come from doc comments and change no
/// stored row, so editing one is no format change.
#[must_use]
pub fn row_schema_sha256(schemas: &BTreeMap<&str, Schema>) -> String {
    let mut strip = RecursiveTransform(|schema: &mut Schema| {
        schema.remove("description");
    });
    let mut hasher = Sha256::new();
    for (name, schema) in schemas
        .iter()
        .filter(|(name, _)| STORED_TYPES.contains(name))
    {
        let mut shape = schema.clone();
        strip.transform(&mut shape);
        hasher.update(name.as_bytes());
        hasher.update(b"\n");
        hasher.update(render(&shape).as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
