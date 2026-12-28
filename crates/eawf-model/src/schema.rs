//! The JSON Schema dump of the stored and wire types: one schema file per
//! type, and the check that every object schema in a dump is closed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Map, Value};

use crate::decision::DecisionRow;
use crate::domain::{
    BatchCreateDoc, CreateRequest, EditRequest, MilestoneCreateDoc, MutationResult,
    RecordAppendRequest, RecordEvidenceAnswer, RecordEvidenceParams, RunCreateDoc, TaskCreateDoc,
    TrackCreateDoc,
};
use crate::entity_read::{EntityListParams, EntityListResult, EntityShowParams, EntityShowResult};
use crate::error::{DomainError, RefusalEnvelope, SuccessEnvelope};
use crate::finding::Finding;
use crate::hub_control::{
    ConfigProposal, ConfigProposeAnswer, HubDrainAnswer, HubDrainParams, ShutdownParams,
    ShutdownResult, StoreUpgradeAnswer,
};
use crate::job::{
    JobControlAnswer, JobControlParams, JobRecord, JobRef, JobStartAnswer, JobStartParams, JobStep,
};
use crate::operations;
use crate::plan::{ApplyPlanParams, ApprovePlanParams, SubmitPlanParams};
use crate::projection::{RouteProjection, RouteReadParams};
use crate::protocol::{StatusParams, StatusResult};
use crate::question::{Question, QuestionSet, Resolution};
use crate::question_read::{
    QuestionAnswer, QuestionAnswerParams, QuestionOpenAnswer, QuestionOpenParams,
    QuestionReadParams, QuestionView,
};
use crate::release::{ReleaseShowParams, ReleaseView};
use crate::repo_ops::{
    RepoAddParams, RepoCodeParams, RepoHandoverAnswer, RepoHandoverParams, RepoInitAnswer,
    RepoInitParams, RepoMoveParams, RepoPruneAnswer, RepoPruneParams, RepoRemoveAnswer,
    WorkspaceCreateParams, WorkspaceMembershipParams, WorkspaceResult,
};
use crate::rows::{BatchRow, CriterionEvidence, MilestoneRow, PlanRevisionRow, TaskRow, TrackRow};
use crate::run::RunRecord;
use crate::runtime_ops::{
    CeilingReadParams, CertificationRequest, CertifyStageResult, CostCeilingView,
    DispatchQueueRead, DispatchQueueView, RunControlAnswer, RunControlParams, RunStallsAnswer,
    RunStallsRead, RunUsageReadParams, RunUsageView, TaskDispatchAnswer, TaskDispatchParams,
};
use crate::seal::Seal;
use crate::setup::SetupEnvelope;
use crate::status::TransitionRequest;
use crate::subscribe::{EventPush, ProjectionPatch, SubscribeAck, SubscribeParams};
use crate::worker::{AgentReport, HubToWorker, WorkerToHub};

/// The keywords whose value maps names to subschemas.
const SCHEMA_MAPS: [&str; 5] = [
    "$defs",
    "definitions",
    "properties",
    "patternProperties",
    "dependentSchemas",
];

/// The keywords whose value is a list of subschemas.
const SCHEMA_LISTS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];

/// The keywords whose value is one subschema.
const SCHEMA_VALUES: [&str; 11] = [
    "additionalProperties",
    "items",
    "not",
    "if",
    "then",
    "else",
    "contains",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
    "additionalItems",
];

fn root<T: JsonSchema>() -> Schema {
    SchemaGenerator::default().into_root_schema_for::<T>()
}

/// Returns the root schema of every stored and wire type, keyed by the name
/// of its schema file without `.json`. Each root schema carries the
/// subschemas of the types it holds under `$defs`. The success envelope's
/// result is any JSON value, because each operation fills it with its own
/// result type.
#[must_use]
pub fn schemas() -> BTreeMap<&'static str, Schema> {
    BTreeMap::from([
        ("AgentReport", root::<AgentReport>()),
        ("ApplyPlanParams", root::<ApplyPlanParams>()),
        ("ApprovePlanParams", root::<ApprovePlanParams>()),
        ("BatchCreateDoc", root::<BatchCreateDoc>()),
        ("BatchRow", root::<BatchRow>()),
        ("CeilingReadParams", root::<CeilingReadParams>()),
        ("CertificationRequest", root::<CertificationRequest>()),
        ("CertifyStageResult", root::<CertifyStageResult>()),
        ("ConfigProposal", root::<ConfigProposal>()),
        ("ConfigProposeAnswer", root::<ConfigProposeAnswer>()),
        ("CostCeilingView", root::<CostCeilingView>()),
        ("CreateRequest", root::<CreateRequest>()),
        ("CriterionEvidence", root::<CriterionEvidence>()),
        ("DecisionRow", root::<DecisionRow>()),
        ("DispatchQueueRead", root::<DispatchQueueRead>()),
        ("DispatchQueueView", root::<DispatchQueueView>()),
        ("DomainError", root::<DomainError>()),
        ("EditRequest", root::<EditRequest>()),
        ("EntityListParams", root::<EntityListParams>()),
        ("EntityListResult", root::<EntityListResult>()),
        ("EntityShowParams", root::<EntityShowParams>()),
        ("EntityShowResult", root::<EntityShowResult>()),
        ("EventPush", root::<EventPush>()),
        ("Finding", root::<Finding>()),
        ("HubDrainAnswer", root::<HubDrainAnswer>()),
        ("HubDrainParams", root::<HubDrainParams>()),
        ("HubToWorker", root::<HubToWorker>()),
        ("JobControlAnswer", root::<JobControlAnswer>()),
        ("JobControlParams", root::<JobControlParams>()),
        ("JobRecord", root::<JobRecord>()),
        ("JobRef", root::<JobRef>()),
        ("JobStartAnswer", root::<JobStartAnswer>()),
        ("JobStartParams", root::<JobStartParams>()),
        ("JobStep", root::<JobStep>()),
        ("MilestoneCreateDoc", root::<MilestoneCreateDoc>()),
        ("MilestoneRow", root::<MilestoneRow>()),
        ("MutationResult", root::<MutationResult>()),
        ("PlanRevisionRow", root::<PlanRevisionRow>()),
        ("ProjectionPatch", root::<ProjectionPatch>()),
        ("Question", root::<Question>()),
        ("QuestionAnswer", root::<QuestionAnswer>()),
        ("QuestionAnswerParams", root::<QuestionAnswerParams>()),
        ("QuestionOpenAnswer", root::<QuestionOpenAnswer>()),
        ("QuestionOpenParams", root::<QuestionOpenParams>()),
        ("QuestionReadParams", root::<QuestionReadParams>()),
        ("QuestionSet", root::<QuestionSet>()),
        ("QuestionView", root::<QuestionView>()),
        ("RecordAppendRequest", root::<RecordAppendRequest>()),
        ("RecordEvidenceAnswer", root::<RecordEvidenceAnswer>()),
        ("RecordEvidenceParams", root::<RecordEvidenceParams>()),
        ("RefusalEnvelope", root::<RefusalEnvelope>()),
        ("ReleaseShowParams", root::<ReleaseShowParams>()),
        ("ReleaseView", root::<ReleaseView>()),
        ("RepoAddParams", root::<RepoAddParams>()),
        ("RepoCodeParams", root::<RepoCodeParams>()),
        ("RepoHandoverAnswer", root::<RepoHandoverAnswer>()),
        ("RepoHandoverParams", root::<RepoHandoverParams>()),
        ("RepoInitAnswer", root::<RepoInitAnswer>()),
        ("RepoInitParams", root::<RepoInitParams>()),
        ("RepoMoveParams", root::<RepoMoveParams>()),
        ("RepoPruneAnswer", root::<RepoPruneAnswer>()),
        ("RepoPruneParams", root::<RepoPruneParams>()),
        ("RepoRemoveAnswer", root::<RepoRemoveAnswer>()),
        ("Resolution", root::<Resolution>()),
        ("RouteProjection", root::<RouteProjection>()),
        ("RouteReadParams", root::<RouteReadParams>()),
        ("RunControlAnswer", root::<RunControlAnswer>()),
        ("RunControlParams", root::<RunControlParams>()),
        ("RunCreateDoc", root::<RunCreateDoc>()),
        ("RunRecord", root::<RunRecord>()),
        ("RunStallsAnswer", root::<RunStallsAnswer>()),
        ("RunStallsRead", root::<RunStallsRead>()),
        ("RunUsageReadParams", root::<RunUsageReadParams>()),
        ("RunUsageView", root::<RunUsageView>()),
        ("Seal", root::<Seal>()),
        ("SetupEnvelope", root::<SetupEnvelope>()),
        ("ShutdownParams", root::<ShutdownParams>()),
        ("ShutdownResult", root::<ShutdownResult>()),
        ("StatusParams", root::<StatusParams>()),
        ("StatusResult", root::<StatusResult>()),
        ("StoreUpgradeAnswer", root::<StoreUpgradeAnswer>()),
        ("SubmitPlanParams", root::<SubmitPlanParams>()),
        ("SubscribeAck", root::<SubscribeAck>()),
        ("SubscribeParams", root::<SubscribeParams>()),
        ("SuccessEnvelope", root::<SuccessEnvelope<Value>>()),
        ("TaskCreateDoc", root::<TaskCreateDoc>()),
        ("TaskDispatchAnswer", root::<TaskDispatchAnswer>()),
        ("TaskDispatchParams", root::<TaskDispatchParams>()),
        ("TaskRow", root::<TaskRow>()),
        ("TrackCreateDoc", root::<TrackCreateDoc>()),
        ("TrackRow", root::<TrackRow>()),
        ("TransitionRequest", root::<TransitionRequest>()),
        ("WorkerToHub", root::<WorkerToHub>()),
        ("WorkspaceCreateParams", root::<WorkspaceCreateParams>()),
        (
            "WorkspaceMembershipParams",
            root::<WorkspaceMembershipParams>(),
        ),
        ("WorkspaceResult", root::<WorkspaceResult>()),
    ])
}

/// Renders `schema` as its schema file holds it: pretty JSON with every
/// object's keys sorted, ending with a newline, so two renderings of one
/// schema are equal byte for byte.
#[must_use]
pub fn render(schema: &Schema) -> String {
    let mut value = schema.as_value().clone();
    value.sort_all_objects();
    format!("{value:#}\n")
}

/// Writes `<dir>/<name>.json` for every schema of [`schemas`], and the
/// operation index as `<dir>/operations.json`, creating `dir` when it is
/// missing.
///
/// # Errors
///
/// Returns the I/O error of the first folder or file that cannot be
/// written.
pub fn dump(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for (name, schema) in schemas() {
        fs::write(dir.join(format!("{name}.json")), render(&schema))?;
    }
    fs::write(dir.join("operations.json"), operations::render())?;
    Ok(())
}

/// Returns the JSON Pointer, as a `#` fragment, of every object schema in
/// `schema` that admits keys it does not name: an object schema whose
/// `additionalProperties` is absent or `true` while it has named
/// `properties`, or is a bare object with neither named properties nor
/// `additionalProperties`.
///
/// A struct parsed with unknown fields refused has `additionalProperties`
/// false. A struct with a flattened field loses that keyword, so its
/// schema has named properties and no `additionalProperties`, and is
/// reported. A typed map, such as a map of Batch keys to Task keys, has
/// `additionalProperties` set to its value schema and no named properties;
/// its keys are data rather than fields, so it is closed, and its value
/// schema is checked in turn. A map to any JSON value is a typed map whose
/// value schema is `true`.
///
/// Only keywords that hold subschemas are walked, so a property named like
/// a keyword is not mistaken for one, and `enum`, `const` and `default`
/// values are never read as schemas.
#[must_use]
pub fn closed_objects(schema: &Value) -> Vec<String> {
    let mut open = Vec::new();
    walk(schema, "#", &mut open);
    open
}

fn walk(schema: &Value, pointer: &str, open: &mut Vec<String>) {
    let Value::Object(map) = schema else {
        return;
    };
    if is_open_object(map) {
        open.push(pointer.to_owned());
    }
    for (keyword, value) in map {
        let here = format!("{pointer}/{}", escape(keyword));
        if SCHEMA_MAPS.contains(&keyword.as_str()) {
            for (name, subschema) in value.as_object().into_iter().flatten() {
                walk(subschema, &format!("{here}/{}", escape(name)), open);
            }
        } else if SCHEMA_LISTS.contains(&keyword.as_str()) {
            for (index, subschema) in value.as_array().into_iter().flatten().enumerate() {
                walk(subschema, &format!("{here}/{index}"), open);
            }
        } else if SCHEMA_VALUES.contains(&keyword.as_str()) {
            walk(value, &here, open);
        }
    }
}

fn is_open_object(map: &Map<String, Value>) -> bool {
    let object_type = match map.get("type") {
        Some(Value::String(name)) => name == "object",
        Some(Value::Array(names)) => names.iter().any(|name| name == "object"),
        _ => false,
    };
    let named = map.contains_key("properties");
    if !object_type && !named {
        return false;
    }
    match map.get("additionalProperties") {
        None => true,
        Some(Value::Bool(admits)) => *admits && named,
        Some(_) => named,
    }
}

/// Escapes one JSON Pointer segment (RFC 6901).
fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}
