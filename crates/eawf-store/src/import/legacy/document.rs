//! The generation document `state.json`: the live rows of every kind,
//! keyed by their keys. 0.7.4 holds some rows bare and some inside an
//! envelope that records the status and time they were carried over.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::error::LegacyError;
use super::rows::{BatchRecord, ImportedRecord, MigratedRecord, MilestoneRecord, TaskRecord};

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
    pub project: BTreeMap<String, StateProject>,
    pub repository: BTreeMap<String, RepositoryRow>,
    #[serde(default)]
    pub sandbox_policy: BTreeMap<String, Enveloped<ImportedRecord<Value>>>,
    pub schema_version: String,
    #[serde(default)]
    pub task: BTreeMap<String, StateTask>,
    #[serde(default)]
    pub track: BTreeMap<String, TrackRecord>,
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
/// or a native Task held bare.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum StateTask {
    Enveloped(Enveloped<MigratedRecord>),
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
    /// `file` is the document's path relative to the main checkout, which
    /// the refusal names.
    ///
    /// # Errors
    ///
    /// [`LegacyError::ProjectRows`] when the document holds no project row
    /// or more than one.
    pub(super) fn project_name(&self, file: &Path) -> Result<ProjectName, LegacyError> {
        let mut rows = self.project.values();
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
            (None, _) | (Some(_), Some(_)) => Err(LegacyError::ProjectRows {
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
    pub track_ids: Value,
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
    pub provider_tuple: Vec<String>,
    pub revision: u64,
    pub status: String,
    pub updated_at: String,
}
