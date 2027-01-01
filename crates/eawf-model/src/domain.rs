//! The requests and answers of the `domain` mutations: the creates, the
//! edit, the record append and the evidence filing, and the receipt every
//! mutation answers with. The transition request is in `status`, the plan
//! submission in `plan`.
//!
//! Every request carries `cwd`, the client's absolute working directory,
//! which selects the repository, and the client's `idempotency_key`.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::keys::{BatchKey, JobKey, MilestoneKey, QuestionSetKey, RunKey, TaskKey, TrackKey};
use crate::plan::{EffortBucket, EvidenceKind};
use crate::rows::{RepoPath, TaskCriterion};
use crate::urn::Urn;

/// The parameters of every `domain.<entity>.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The entity to admit; it addresses the key its `spec` names in the
    /// selected repository.
    pub urn: Urn,
    /// The entity's revision the sender read: 0, as it does not exist yet.
    pub expected_revision: u64,
    /// The client's name for the request.
    pub idempotency_key: String,
    /// Who asked, as a principal key; the record's actor.
    pub actor: String,
    /// The entity's create document: a [`TrackCreateDoc`],
    /// [`MilestoneCreateDoc`], [`BatchCreateDoc`], [`TaskCreateDoc`] or
    /// [`RunCreateDoc`], as the operation's kind selects.
    pub spec: Value,
}

/// The create document of a Track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackCreateDoc {
    /// The Track's key.
    pub key: TrackKey,
    /// The Track's name.
    pub name: String,
}

/// The create document of a Milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneCreateDoc {
    /// The Milestone's key.
    pub key: MilestoneKey,
    /// The Track it belongs to; it must exist.
    pub track: TrackKey,
    /// The Milestone's title.
    pub title: String,
    /// The long-form purpose.
    pub description: String,
}

/// The create document of a Batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchCreateDoc {
    /// The Batch's key.
    pub key: BatchKey,
    /// The Milestone it belongs to; it must exist and be PLANNED or ACTIVE.
    pub milestone: MilestoneKey,
    /// What the Batch delivers, at most 72 characters; none when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The create document of a Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskCreateDoc {
    /// The Task's key.
    pub key: TaskKey,
    /// The Task's title.
    pub title: String,
    /// The Task kind; the default kind when absent.
    #[serde(default)]
    pub kind: Option<String>,
    /// Why the Task exists.
    pub intent: String,
    /// The Task's criteria.
    #[serde(default)]
    pub criteria: Vec<TaskCriterion>,
    /// The paths the Task may write.
    #[serde(default)]
    pub write_claims: Vec<RepoPath>,
    /// The effort bucket the Task is sized at; none when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_bucket: Option<EffortBucket>,
}

/// The create document of a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCreateDoc {
    /// The Run's key.
    pub key: RunKey,
    /// The Task the Run works for; it must exist.
    #[serde(default)]
    pub task_key: Option<TaskKey>,
    /// The skill job the Run works for.
    #[serde(default)]
    pub job_key: Option<JobKey>,
    /// The Run this one retries; it must exist.
    #[serde(default)]
    pub retry_of: Option<RunKey>,
}

/// The parameters of `domain.edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditRequest {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The Milestone or Track to edit.
    pub entity: EditTarget,
    /// The fields to set, at least one: a Milestone takes `title` and
    /// `description`, a Track takes `name`.
    pub set: EditFields,
    /// The revision of the entity the sender read.
    pub expected_revision: u64,
    /// The client's name for the request.
    pub idempotency_key: String,
}

/// The entity `domain.edit` changes, by its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EditTarget {
    /// A Milestone.
    Milestone(MilestoneKey),
    /// A Track.
    Track(TrackKey),
}

/// The fields `domain.edit` sets; which ones a kind takes is checked by
/// the operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFields {
    /// A Milestone's new title.
    #[serde(default)]
    pub title: Option<String>,
    /// A Milestone's new long-form purpose.
    #[serde(default)]
    pub description: Option<String>,
    /// A Track's new name.
    #[serde(default)]
    pub name: Option<String>,
}

/// The kinds of record `domain.record.append` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppendKind {
    /// An audit.
    Audit,
    /// A Decision.
    Decision,
    /// An artifact.
    Artifact,
}

impl AppendKind {
    /// Returns the name the wire carries, such as `audit`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Audit => "audit",
            Self::Decision => "decision",
            Self::Artifact => "artifact",
        }
    }
}

/// The parameters of `domain.record.append`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordAppendRequest {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// Which record it is.
    pub kind: AppendKind,
    /// The record; client content, so its shape stays open.
    pub record: Map<String, Value>,
    /// The client's name for the request.
    pub idempotency_key: String,
}

/// The parameters of `runtime.delivery.record_evidence`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordEvidenceParams {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The entity the evidence is about; it must exist.
    pub urn: Urn,
    /// Who asked, as a principal key; the record's actor.
    pub actor: String,
    /// The client's name for the request.
    pub idempotency_key: String,
    /// The subject's revision the sender read; `None` sends no anchor.
    #[serde(default)]
    pub expected_revision: Option<u64>,
    /// What kind of record the evidence is.
    pub kind: EvidenceKind,
    /// What it shows; not blank.
    pub summary: String,
}

/// The answer of `runtime.delivery.record_evidence`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordEvidenceAnswer {
    /// The key of the evidence row, such as `EVD-0001`.
    pub evidence_ref: String,
    /// Whether this call filed the row; `false` on a replay.
    pub created: bool,
}

/// What a committed mutation left behind; a replay of its request answers
/// the same receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// The hub operation that committed it.
    pub operation: String,
    /// The entity or record it wrote, such as `ABC-0001`, `EVD-0001` or
    /// `audit@4812` for an appended record and its `seq`.
    pub entity_ref: String,
    /// The entity's revision before; `None` for a create and for an
    /// appended record.
    pub revision_before: Option<u64>,
    /// The entity's revision after; `None` for an appended record.
    pub revision_after: Option<u64>,
    /// The `seq` of the record in its log stream.
    pub seq: u64,
    /// The write time of the record.
    pub at: String,
    /// The client's name for the request.
    pub idempotency_key: String,
}

/// The `result` of the envelope a domain mutation answers with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MutationResult {
    /// What the mutation wrote; `None` for a dry run, which writes nothing.
    /// The approval of a plan writes nothing either and answers the receipt
    /// of the operator's sealed answer.
    pub receipt: Option<Receipt>,
    /// Whether this answer repeats the first answer to the same key.
    pub replayed: bool,
    /// Whether the request was a dry run.
    pub dry_run: bool,
    /// The question set the hub opened for the operator about what was
    /// written, such as the plan question of a submitted plan, or the one
    /// whose answer approves a plan; absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<QuestionSetKey>,
}

/// Whether a terminal shows nothing for `c`, or moves, colours or reorders
/// text for it: the control characters, the line and paragraph separators,
/// the bidirectional controls and the characters without a width.
#[must_use]
pub fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}
