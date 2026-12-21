//! The generation document `state.json`: the live rows of every kind,
//! keyed by their keys. 0.7.4 holds some rows bare and some inside an
//! envelope that records the status and time they were carried over.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::error::LegacyError;
use super::rows::{
    BatchRecord, ContinuedRecord, ImportedRecord, MigratedRecord, MilestoneRecord, TaskRecord,
};

/// The generation document, with every kind 0.7.4 writes; a kind a tree
/// never used is absent and reads as empty.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateDocument {
    #[serde(default)]
    pub batch: BTreeMap<String, BatchRecord>,
    #[serde(default)]
    pub campaign: BTreeMap<String, CampaignRecord>,
    pub canonical_sequence: u64,
    #[serde(default)]
    pub milestone: BTreeMap<String, MilestoneRecord>,
    #[serde(default)]
    pub open_question: BTreeMap<String, OpenQuestion>,
    #[serde(default)]
    pub pending_action: BTreeMap<String, PendingAction>,
    #[serde(default)]
    pub plan_revision: BTreeMap<String, PlanRevision>,
    /// Absent in a tree whose project row 0.7.4 never carried over; the
    /// project code then comes from the repository row.
    #[serde(default)]
    pub project: BTreeMap<String, StateProject>,
    pub repository: BTreeMap<String, RepositoryRow>,
    #[serde(default)]
    pub sandbox_policy: BTreeMap<String, Enveloped<ImportedRecord<Value>>>,
    pub schema_version: String,
    #[serde(default)]
    pub task: BTreeMap<String, StateTask>,
    #[serde(default)]
    pub track: BTreeMap<String, TrackRecord>,
    /// The 0.6 goals 0.7.4 carried over as Track outcomes, which the
    /// importer keeps as legacy records.
    #[serde(default)]
    pub track_outcome: BTreeMap<String, Enveloped<ImportedRecord<Value>>>,
}

/// A row of the generation document inside its carry-over envelope.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enveloped<T> {
    pub payload: T,
    pub recorded_at: String,
    pub status: String,
}

/// A Task of the generation document: a migrated 0.6 Task in its envelope,
/// the same envelope with the status changes 0.7.4 applied to it later, or
/// a native Task held bare.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum StateTask {
    Enveloped(Enveloped<MigratedRecord>),
    Continued(ContinuedRecord),
    Bare(TaskRecord),
}

/// The project row of the generation document: carried over from the 0.6
/// store inside its envelope, or held bare.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum StateProject {
    Enveloped(Enveloped<ImportedRecord<ProjectRow>>),
    Bare(ProjectRow),
}

/// The project code and name the converted configuration takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectName {
    pub code: String,
    /// The row's `title`; 0.7.4 project rows have no `name` field.
    pub name: String,
}

impl StateDocument {
    /// Returns the code and name of the document's one project row.
    ///
    /// A document with no project row names its project through its one
    /// repository row, whose key 0.7.4 sets to the project code; the code
    /// then is the name too, as the document records no title.
    ///
    /// `file` is the document's path relative to the main checkout, which
    /// the refusal names.
    ///
    /// # Errors
    ///
    /// [`LegacyError::ProjectRows`] when the document holds more than one
    /// project row, or none and not exactly one repository row.
    pub(super) fn project_name(&self, file: &Path) -> Result<ProjectName, LegacyError> {
        let mut rows = self.project.values();
        let mut repositories = self.repository.values();
        match (rows.next(), rows.next()) {
            (Some(project), None) => {
                let row = match project {
                    StateProject::Enveloped(envelope) => &envelope.payload.payload,
                    StateProject::Bare(row) => row,
                };
                Ok(ProjectName {
                    code: row.code.clone(),
                    name: row.title.clone(),
                })
            }
            (None, _) => match (repositories.next(), repositories.next()) {
                (Some(repository), None) => Ok(ProjectName {
                    code: repository.key.clone(),
                    name: repository.key.clone(),
                }),
                _ => Err(LegacyError::ProjectRows {
                    file: file.to_path_buf(),
                    found: 0,
                }),
            },
            (Some(_), Some(_)) => Err(LegacyError::ProjectRows {
                file: file.to_path_buf(),
                found: self.project.len(),
            }),
        }
    }
}

/// The project row, bare or inside an `imported` envelope.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRow {
    pub code: String,
    pub default_branch: String,
    pub description: Option<String>,
    pub domains: Vec<String>,
    pub repo_urn: String,
    pub slug: String,
    pub status: String,
    pub title: String,
    /// Absent on a project row carried over from a 0.6 store that had none.
    pub track_ids: Option<Value>,
    pub weekly_eu_target: Option<Value>,
}

/// A repository row of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRow {
    pub created_at: String,
    pub head_sha: String,
    pub key: String,
    pub revision: u64,
    pub updated_at: String,
    pub urn: String,
}

/// A Track of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackRecord {
    pub campaign_refs: Value,
    pub charter: String,
    pub created_at: String,
    pub in_scope: Vec<String>,
    pub key: String,
    pub milestone_refs: Value,
    pub origin: Value,
    pub out_of_scope: Vec<String>,
    pub owner: Value,
    pub policy: Value,
    pub revision: u64,
    pub scope: Value,
    pub status: String,
    pub title: String,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
}

/// A campaign of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignRecord {
    pub approved_plan_digest: String,
    pub artifact_revision_refs: Vec<String>,
    pub created_at: String,
    pub evidence_budget: Value,
    pub idempotency_key: String,
    pub key: String,
    pub method_policy: Value,
    pub origin: Value,
    pub plan_revision: u64,
    pub plan_steps: Value,
    pub question_context: Value,
    pub revision: u64,
    pub status: String,
    pub stop: Value,
    pub title: String,
    pub track_ref: String,
    pub uid: String,
    pub updated_at: String,
    pub urn: String,
}

/// An open question of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenQuestion {
    pub answer_refs: Value,
    pub blocking: bool,
    pub chosen_option_key: Option<String>,
    pub created_at: String,
    pub default_key: Option<String>,
    pub drop_reason: Option<String>,
    pub escalated_by_deadline: Option<Value>,
    pub key: String,
    pub late_answers: Value,
    pub options: Value,
    pub origin: Value,
    pub override_until: Option<Value>,
    pub question: String,
    pub rationale: Option<String>,
    pub reply: Value,
    pub resolution_actor: String,
    pub resolved_at: String,
    pub revision: u64,
    pub scope_ref: String,
    pub status: String,
    pub superseded_by_question_ref: Option<String>,
    pub uid: String,
    pub updated_at: String,
    pub urgency: String,
    pub urn: String,
}

/// A pending action of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingAction {
    pub assignee_ref: Option<String>,
    pub bundle_digest: Option<String>,
    pub created_at: String,
    pub default_on_timeout: Option<Value>,
    pub default_policy: Option<Value>,
    pub dispositions: Value,
    pub harness_attestation: Option<Value>,
    pub id: String,
    pub idempotency_key: String,
    pub kind: String,
    pub options: Value,
    pub override_until: Option<Value>,
    pub question: String,
    pub receipt_ref: Option<String>,
    pub recommendation_rationale: Option<String>,
    pub recommended_option_id: Option<String>,
    pub requested_by: Value,
    pub resolution_actor: Option<Value>,
    pub revision: u64,
    pub selected_option_id: Option<String>,
    pub status: String,
    pub subject_ref: String,
    pub terms: Option<Value>,
    pub updated_at: String,
    pub urn: String,
}

/// A PlanRevision of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRevision {
    pub approval: Option<Value>,
    pub author: Value,
    pub base_state_revision: u64,
    pub body: Value,
    pub content_digest: String,
    pub created_at: String,
    pub head_bindings: Value,
    pub key: String,
    pub parent_key: Option<String>,
    pub policy_revision: u64,
    /// Absent on PlanRevisions written before 0.7.4 recorded the provider.
    pub provider_tuple: Option<Vec<String>>,
    pub revision: u64,
    pub status: String,
    pub updated_at: String,
}

/// The statuses a Task never leaves; the status projection is never laid
/// over a Task in one of them.
const TERMINAL: [&str; 3] = ["COMPLETED", "CANCELLED", "FAILED"];

/// The generation's `local/status.json`: the machine-local half of the
/// generation document. 0.7.4 keeps the fields a claimed, running or
/// finished Task rewrites here, so a Task in flight never changes a
/// tracked file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum StatusFile {
    /// A projection bound by digest to the committed bytes it completes.
    Bound(StatusProjection),
    /// A projection with no `base`, written before Task definitions were
    /// committed: whole Task rows that replace the document's.
    Unbound(UnboundStatus),
}

/// A status projection bound by digest to the committed document it
/// completes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusProjection {
    /// The sha256 hex digest of the committed document it belongs to.
    pub base: String,
    /// The projection this one replaced, kept until the committed write
    /// that goes with it lands.
    pub previous: Option<PreviousProjection>,
    pub status: StatusHalf,
}

/// The projection a two-file write replaced, under the digest of the
/// committed document it belonged to.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousProjection {
    pub base: String,
    /// `None` when that committed document was read alone.
    pub projection: Option<Box<StatusFile>>,
}

/// A status projection with no `base`: the Task rows, the Run rows and the
/// sequence, each replacing the document's own.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnboundStatus {
    #[serde(default)]
    pub task: BTreeMap<String, StateTask>,
    /// The Run rows, which the importer does not convert.
    #[serde(default)]
    pub run: BTreeMap<String, Value>,
    pub canonical_sequence: Option<u64>,
}

/// The local half of the generation document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusHalf {
    /// The live sequence, ahead of the committed one after local writes;
    /// `None` in a half written before the tree's first write.
    pub canonical_sequence: Option<u64>,
    /// The Run rows, which the importer does not convert.
    #[serde(default)]
    pub run: BTreeMap<String, Value>,
    /// The in-flight fields of each Task in a claimed, running or finished
    /// state, by Task key.
    #[serde(default)]
    pub task: BTreeMap<String, InFlightTask>,
}

/// The fields of a Task that its claim, start and completion rewrite.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InFlightTask {
    pub active_run_ref: Option<String>,
    pub claimed_by: Option<String>,
    pub first_claimed_at: Option<String>,
    pub integrated_binding: Option<Value>,
    pub revision: u64,
    pub status: String,
    pub updated_at: String,
}

impl StateDocument {
    /// Lays `file` over the document as 0.7.4 reads it, `digest` naming
    /// this document's bytes.
    ///
    /// An unbound file replaces the document's Task rows with its own, and
    /// its sequence the document's when it holds one. A bound one whose
    /// own base is another document's and whose previous base is this
    /// one's is read through its previous projection; else its half is
    /// laid over as it stands: each Task entry replaces the in-flight
    /// fields of a bare Task row that is not terminal, an entry whose row
    /// is absent, terminal or carried over from 0.6 is skipped, and the
    /// live sequence is the larger of the two.
    pub(super) fn overlay(&mut self, file: &StatusFile, digest: &str) {
        let projection = match file {
            StatusFile::Unbound(unbound) => {
                self.task.clone_from(&unbound.task);
                if let Some(sequence) = unbound.canonical_sequence {
                    self.canonical_sequence = sequence;
                }
                return;
            }
            StatusFile::Bound(projection) => projection,
        };
        if let Some(previous) = &projection.previous
            && projection.base != digest
            && previous.base == digest
        {
            if let Some(file) = &previous.projection {
                self.overlay(file, digest);
            }
            return;
        }
        let half = &projection.status;
        if let Some(live) = half.canonical_sequence {
            self.canonical_sequence = self.canonical_sequence.max(live);
        }
        for (key, entry) in &half.task {
            if let Some(StateTask::Bare(task)) = self.task.get_mut(key)
                && !TERMINAL.contains(&task.status.as_str())
            {
                task.active_run_ref.clone_from(&entry.active_run_ref);
                task.claimed_by.clone_from(&entry.claimed_by);
                task.first_claimed_at.clone_from(&entry.first_claimed_at);
                task.integrated_binding
                    .clone_from(&entry.integrated_binding);
                task.revision = entry.revision;
                task.status.clone_from(&entry.status);
                task.updated_at.clone_from(&entry.updated_at);
            }
        }
    }
}
