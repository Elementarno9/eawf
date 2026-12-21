//! The closed payload types of the generation's ledger and history rows.
//!
//! Each struct holds exactly the payload keys 0.7.4 wrote for one row shape
//! (shape: row status plus payload key set), under their 0.7.4 names, so an
//! added or misspelt key refuses the line. `None` stands for both null and
//! an absent key. Nested values below the payload keys stay raw JSON: they
//! are legacy content the importer carries, and the line-level duplicate
//! check still covers them.

use serde::Deserialize;
use serde_json::Value;

/// A payload holding its record under one `payload` key, as native
/// Decision, audit and artifact rows do.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wrapped<T> {
    pub payload: T,
}

/// A row carried over from the 0.6 store, row status `imported`: the 0.6
/// record in `payload` with the digest and origin of the conversion.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportedRecord<P> {
    pub origin: Value,
    pub payload: P,
    pub payload_digest: String,
    pub record_key: String,
    pub source_collection: String,
    pub target: String,
    pub urn: Option<String>,
}

/// A Milestone, Batch or Task migrated from the 0.6 store: the legacy shape,
/// keyed by `target` and `target_status`. Legacy phases such as `P00` carry
/// this shape with no `MLS-` key.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigratedRecord {
    pub annotations: Vec<String>,
    pub continuation: Option<Value>,
    pub criteria: Value,
    pub deferred_fields: Value,
    pub ledger_annotations: Vec<String>,
    pub legacy_refs: Value,
    pub legacy_session_ref: Option<String>,
    pub lifecycle: String,
    pub minted_runs: Value,
    pub obsolete: bool,
    pub origin: Value,
    pub record: Value,
    pub resolution: Option<Value>,
    pub source_collection: String,
    pub target: String,
    pub target_status: String,
    pub unreachable_shas: Option<Value>,
}

/// A migrated record continued by a later status, row status `DROPPED`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuedRecord {
    pub continuation: Value,
    pub payload: MigratedRecord,
    pub recorded_at: String,
    pub status: String,
}

/// A native Task, in the ledger and bare in the generation document. Its
/// optional fields cover the 19 field combinations 0.7.4 wrote.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRecord {
    pub active_run_ref: Option<String>,
    pub batch_ref: Option<String>,
    pub claimed_by: Option<String>,
    pub contract_revision: u64,
    pub created_at: String,
    pub criteria: Value,
    pub depends_on: Option<Vec<String>>,
    pub description: Option<String>,
    pub due_scope: Option<String>,
    pub effort: Option<String>,
    pub exclusive: Option<bool>,
    pub first_claimed_at: Option<String>,
    pub integrated_binding: Option<Value>,
    pub intent: String,
    pub key: String,
    pub origin: Value,
    pub priority: String,
    pub revision: u64,
    pub role: Option<String>,
    pub status: String,
    pub title: Option<String>,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
    pub write_claims: Option<Vec<String>>,
}

/// A Task released from its Batch, `payload_kind` `task_release`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRelease {
    pub actor: String,
    pub cause: String,
    pub new_revision: u64,
    pub payload_kind: String,
    pub prior_revision: u64,
    pub recorded_at: String,
    pub target_batch_ref: String,
    pub task_ref: String,
}

/// A native Batch, in the ledger and in the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRecord {
    pub created_at: String,
    pub current_head_binding: Option<Value>,
    pub failure: Option<Value>,
    pub key: String,
    pub milestone_ref: String,
    pub origin: Value,
    pub repository_ref: String,
    pub revision: u64,
    pub status: String,
    /// `None` for a PLANNED Batch not yet bound to a branch.
    pub target_branch: Option<String>,
    pub task_refs: Vec<String>,
    pub title: Option<String>,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
}

/// An integration generation selected for a Batch, row status `selected`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchGeneration {
    pub affected_criterion_ids: Vec<String>,
    pub affected_task_refs: Vec<String>,
    pub batch_ref: String,
    pub changed_paths: Vec<String>,
    pub created_at: String,
    pub diff_digest: String,
    pub generation: u64,
    pub id: String,
    pub integrated_revision: Value,
    pub integration_policy_digest: String,
    pub parent_generation_id: Option<String>,
    pub patch_digest: String,
    pub selected: bool,
    pub source_base: Value,
    pub source_candidate_bundle_id: String,
    pub target_base: Value,
    pub tree_digest: String,
}

/// A landed commit adopted for a Batch, `payload_kind` `landed_adoption`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandedAdoption {
    pub adopted_at: String,
    pub adopted_by: String,
    pub base_commit: String,
    pub batch_ref: String,
    pub changed_paths: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub head_sha: String,
    pub parent_sha: String,
    pub payload_kind: String,
    pub report_verdict: String,
    pub target_branch: String,
    pub target_head_sha: String,
    pub task_refs: Vec<String>,
    pub tree_sha: String,
}

/// A Batch observed landed on its target branch, row status `landed`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchLanded {
    pub awaited_head_sha: Option<String>,
    pub batch_ref: String,
    pub cause: Option<Value>,
    pub from_status: String,
    pub matched_head_sha: String,
    pub observed_at: String,
    pub observed_facts: Vec<String>,
    pub outcome: String,
    pub path: Vec<String>,
    pub reason: String,
    pub target_branch: String,
    pub to_status: String,
}

/// A native Milestone, in the ledger and in the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MilestoneRecord {
    pub acceptance_bundle_revision: Option<u64>,
    pub acceptance_journey: Value,
    pub accepted_binding: Option<Value>,
    pub appetite: Value,
    pub contributing_track_refs: Value,
    pub created_at: String,
    pub description: Option<String>,
    pub exclusions: Vec<String>,
    pub key: String,
    pub origin: Value,
    pub outcome: String,
    pub primary_track_ref: String,
    pub required_batch_refs: Vec<String>,
    pub revision: u64,
    pub status: String,
    pub target_date: Option<String>,
    pub title: String,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
}

/// A Milestone acceptance bundle revision, row status `revision-<n>`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceBundle {
    pub accepted_binding: Value,
    pub milestone_ref: String,
    pub repair_reason: Option<Value>,
    pub required_batch_refs: Vec<String>,
    pub revision: u64,
    pub sealed_at: String,
    pub steps: Value,
    pub supersedes_digest: Option<String>,
    pub supersedes_revision: Option<u64>,
}

/// A Milestone readmitted for acceptance, row status `readmitted`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MilestoneReadmission {
    pub actor: String,
    pub milestone_ref: String,
    pub revision: u64,
}

/// A native Decision, the inner payload of its ledger row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecord {
    pub alternatives: Value,
    pub chosen_option_key: String,
    pub consequences: Vec<String>,
    pub created_at: String,
    pub decision: String,
    pub effective_policy_revision: u64,
    pub evidence_refs: Vec<String>,
    pub hypothesis_refs: Value,
    pub key: String,
    pub no_alternative_reason: Option<String>,
    pub ratified_at: Option<String>,
    pub ratified_by: Option<String>,
    pub rationale: String,
    pub resolved_question_refs: Vec<String>,
    pub scope_ref: String,
    pub status: String,
    pub superseded_by: Option<String>,
    pub supersedes: Option<String>,
    pub title: String,
}

/// The 0.6 Decision an `imported` Decision row carries; its own `status` is the
/// Decision's.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyDecision {
    pub alternatives: Vec<String>,
    pub consequences: Value,
    pub created_at: String,
    pub description: Option<String>,
    pub id: String,
    pub obsoleted_at: Option<String>,
    pub rationale: String,
    pub scope_id: String,
    pub status: String,
    pub superseded_by: Option<String>,
    pub title: String,
}

/// The 0.6 incident an `imported` incident row carries.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyIncident {
    pub cause: String,
    pub closed_at: Option<String>,
    pub corrective_action_ids: Vec<String>,
    pub description: Option<String>,
    pub id: String,
    pub opened_at: String,
    pub report_artifact_id: Option<String>,
    pub root_cause: Option<String>,
    pub scope_id: String,
    pub severity: String,
    pub status: String,
    pub title: String,
}

/// An audit, the inner payload of a `recorded` audit row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditRecord {
    pub check_results: Value,
    pub created_at: String,
    pub id: String,
    pub integrity_results: Value,
    pub kind: String,
    /// `None` for an audit recorded without a report artifact.
    pub report_artifact_id: Option<String>,
    pub scope_id: String,
    pub status: String,
    pub verdict: String,
}

/// A recorded artifact, the inner payload of a `recorded` artifact row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRecord {
    pub created_at: String,
    pub id: String,
    pub kind: String,
    pub metadata: Value,
    /// `None` for an artifact recorded without its digest.
    pub sha256: Option<String>,
    /// `None` for an artifact recorded without its size.
    pub size_bytes: Option<u64>,
    pub uri: String,
    pub urn: String,
}

/// An artifact revision with its text, `payload_kind` `artifact_revision`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRevision {
    pub payload_kind: String,
    pub revision: Value,
    pub text: String,
}

/// A content artifact of a Run, `payload_kind` `content_artifact`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentArtifact {
    pub artifact_ref: String,
    pub lines: Vec<String>,
    pub payload_kind: String,
    pub recorded_at: String,
    pub run_ref: String,
    pub total_lines: u64,
    pub unreachable_shas: Option<Value>,
    pub withheld_lines: u64,
}

/// A spike report, `payload_kind` `spike_report`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpikeReport {
    pub artifact_ref: String,
    pub content_digest: String,
    pub payload_kind: String,
    pub report: Value,
    pub schema_version: String,
}

/// An artifact, audit or memory row carried over from the 0.6 store, row status
/// `imported`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreImport {
    pub alias: String,
    pub ledger: String,
    pub origin: Value,
    pub payload: Value,
    pub payload_digest: String,
    pub source_collection: String,
    pub source_id: String,
    pub store_only: bool,
}

/// A native memory note, `payload_kind` `memory_note`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryNote {
    pub body: String,
    pub confidence: String,
    pub created_at: String,
    pub expired_at: Option<String>,
    pub id: String,
    pub payload_kind: String,
    pub promoted_to_artifact_id: Option<String>,
    pub review_due: Option<Value>,
    pub scope_id: String,
    pub source_ref: Option<String>,
    pub status: String,
    pub summary: String,
    pub tier: String,
    pub title: String,
}

/// An estimate or actual carried over from the 0.6 store, row status
/// `imported`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationImport {
    pub calibration_excluded: Option<bool>,
    pub kind: String,
    pub map_key: String,
    /// The 0.6 fields 0.7.4 set to null on the way over, by name.
    pub nulled_fields: Option<Vec<String>>,
    pub origin: Value,
    pub payload: Value,
    pub quality_marker: String,
    pub source_collection: String,
    pub source_row_id: String,
    /// `None` for a row of a 0.6 wave that named no Task.
    pub task_ref: Option<String>,
}

/// A 0.6 session or worktree row of `legacy.jsonl`, row status `imported`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyImport {
    pub alias: String,
    pub annotations: Value,
    pub minted_records: Value,
    pub origin: Value,
    pub payload: Value,
    pub payload_digest: String,
    pub source_collection: String,
    pub source_id: String,
}

/// A campaign finding, row status `held`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignFinding {
    pub campaign_ref: String,
    pub clipped: Option<bool>,
    pub consumed_at: Option<String>,
    pub consumed_by_milestone_ref: Option<String>,
    pub created_at: String,
    pub disposition: String,
    pub key: String,
    pub origin: Value,
    pub revision: u64,
    pub statement: String,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
}

/// An evidence row, row status `recorded`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRecord {
    pub id: String,
    pub kind: String,
    pub recorded_at: String,
    pub summary: String,
    pub unreachable_shas: Option<Value>,
}

/// A gate run receipt, row status `pass`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateRun {
    pub argv: Vec<String>,
    pub criterion_id: String,
    pub duration_ms: u64,
    pub ended_at: String,
    pub exit_status: u64,
    pub freshness_key: String,
    pub gate_id: String,
    pub passed: bool,
    pub started_at: String,
    pub status: String,
    pub stderr_digest: String,
    pub stdout_digest: String,
    pub subject: String,
}

/// A gate proof receipt of a Task, `payload_kind` `proof_receipt`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofReceipt {
    pub gate: Value,
    pub payload_kind: String,
    pub receipt: Value,
    pub task_ref: String,
}

/// A sandbox decision, `payload_kind` `sandbox_decision`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxDecision {
    pub call_id: String,
    pub decided_at: String,
    pub decision: String,
    pub payload_kind: String,
    pub policy_revision: u64,
    pub reason: String,
    pub rule: String,
    pub rule_value: String,
    pub run_ref: String,
    pub schema_version: String,
    pub tool_id: String,
}

/// A semantic tool receipt, `payload_kind` `semantic_receipt`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticReceipt {
    pub call_id: String,
    pub idempotency_key: String,
    pub payload_digest: String,
    pub payload_kind: String,
    pub receipt_id: String,
    pub recorded_at: String,
    pub refused_check: Option<String>,
    pub result: Value,
    pub run_ref: String,
    pub schema_version: String,
    pub tool_id: String,
}

/// A host call receipt, `payload_kind` `host_call_receipt`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCallReceipt {
    pub call_id: String,
    pub payload_kind: String,
    pub receipt_id: String,
    pub recorded_at: String,
    pub result: Value,
    pub run_ref: String,
    pub schema_version: String,
    pub tool_id: String,
}

/// One line of a change history, committed or local.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRow {
    pub actor_ref: String,
    pub canonical_sequence: u64,
    pub change_id: String,
    pub changes: Value,
    pub collection: String,
    pub event_name: String,
    pub record_key: String,
    pub recorded_at: String,
    pub revision_after: Option<u64>,
    pub revision_before: Option<u64>,
    pub tier: String,
}
