//! The requests and answers of `entity.show` and `entity.list`: one record
//! of an entity group with its revision, or a summary row of every record
//! of the group.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::decision::DecisionRow;
use crate::plan::{EffortBucket, PlanRevisionProposal};
use crate::rows::BlobRef;
use crate::seal::Version;
use crate::urn::Urn;

/// An entity group the entity reads serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EntityGroup {
    /// Milestones, with the display status of their seal.
    Milestone,
    /// PlanRevisions.
    Plan,
    /// Batches.
    Batch,
    /// Tasks, with their effective status.
    Task,
    /// Runs whose status moved since the repository's writer started.
    Run,
    /// Tracks.
    Track,
    /// Decisions of the committed Decision file.
    Decision,
    /// Pending actions.
    Action,
    /// Released versions, as the imported seals name them.
    Release,
    /// Open questions.
    Question,
}

impl EntityGroup {
    /// Every group, in the order a key of the wrong kind is looked up.
    pub const ALL: [Self; 10] = [
        Self::Milestone,
        Self::Plan,
        Self::Batch,
        Self::Task,
        Self::Run,
        Self::Track,
        Self::Decision,
        Self::Action,
        Self::Release,
        Self::Question,
    ];

    /// Returns the group's command-line word, such as `plan`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Milestone => "milestone",
            Self::Plan => "plan",
            Self::Batch => "batch",
            Self::Task => "task",
            Self::Run => "run",
            Self::Track => "track",
            Self::Decision => "decision",
            Self::Action => "action",
            Self::Release => "release",
            Self::Question => "question",
        }
    }
}

/// The parameters of `entity.show`: one record of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityShowParams {
    /// The absolute working directory of the client.
    pub cwd: PathBuf,
    /// The group the key belongs to.
    pub group: EntityGroup,
    /// The record's key.
    pub key: String,
}

/// The answer of `entity.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityShowResult {
    /// The record.
    pub record: EntityRecord,
}

/// One record of an entity group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityRecord {
    /// The record's key; a release's is its version.
    pub key: String,
    /// The record's address; `None` for a group no URN kind spells.
    pub urn: Option<Urn>,
    /// The record's revision: its own, else one plus each continuation
    /// move of an imported record.
    pub revision: u64,
    /// The effective status: a Task's last status record, a sealed
    /// Milestone's display status, else the stored one. An imported
    /// record keeps a legacy status the current model lacks as written.
    pub status: Option<String>,
    /// The record's title; an open question's or pending action's is its
    /// question.
    pub title: Option<String>,
    /// The key of the record this one is filed under: a Milestone's
    /// Track, a Batch's or PlanRevision's Milestone, a Task's Batch.
    pub parent: Option<String>,
    /// The fields of the record's group.
    pub detail: EntityDetail,
}

/// The fields one group's record carries beyond the common ones; the
/// variant names the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum EntityDetail {
    /// A Milestone.
    Milestone(MilestoneDetail),
    /// A PlanRevision.
    Plan(PlanDetail),
    /// A Batch.
    Batch(BatchDetail),
    /// A Task.
    Task(TaskDetail),
    /// A Run.
    Run(RunDetail),
    /// A Track.
    Track(TrackDetail),
    /// A Decision row of the committed Decision file.
    Decision(DecisionRow),
    /// A pending action.
    Action(ActionDetail),
    /// A release.
    Release(ReleaseDetail),
    /// An open question.
    Question(QuestionDetail),
}

/// The fields of a Milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneDetail {
    /// The long-form purpose.
    pub description: Option<String>,
    /// The Batches cut under it, by key.
    pub batches: Vec<String>,
    /// Whether a seal of it is committed.
    pub sealed: bool,
    /// The released version an imported seal names.
    pub imported_version: Option<Version>,
}

/// The fields of a PlanRevision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDetail {
    /// The revision's body in the blob store.
    pub body: Option<BlobRef>,
    /// The proposal as submitted through the hub; none for a revision
    /// imported from eawf 0.7.4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Box<PlanRevisionProposal>>,
}

/// The fields of a Batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchDetail {
    /// The Tasks of the Batch, by key.
    pub tasks: Vec<String>,
}

/// The fields of a Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskDetail {
    /// Why the Task exists.
    pub intent: Option<String>,
    /// The Task's priority, as stored.
    pub priority: Option<String>,
    /// The criteria the Task declares.
    pub criteria: Vec<CriterionText>,
    /// The paths the Task may write.
    pub write_claims: Vec<String>,
    /// The effort bucket the Task is sized at; none for a Task created
    /// without one.
    pub effort_bucket: Option<EffortBucket>,
}

/// One declared criterion of a Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriterionText {
    /// The criterion's id, as stored.
    pub id: String,
    /// What the criterion requires.
    pub text: String,
}

/// The fields of a Run: none beyond the common ones yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunDetail {}

/// The fields of a Track: none beyond the common ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackDetail {}

/// The fields of a pending action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionDetail {
    /// The action's kind, as stored.
    pub kind: Option<String>,
    /// The address of the record the action is about.
    pub subject: Option<String>,
    /// The one principal the action is addressed to.
    pub assignee: Option<String>,
}

/// The fields of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseDetail {
    /// The Milestones the release shipped, by key.
    pub milestones: Vec<String>,
}

/// The fields of an open question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionDetail {
    /// The key of the option chosen, once answered.
    pub chosen_option: Option<String>,
}

/// The parameters of `entity.list`: every record of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityListParams {
    /// The absolute working directory of the client.
    pub cwd: PathBuf,
    /// The group to list.
    pub group: EntityGroup,
}

/// The answer of `entity.list`: one row per record, in key order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityListResult {
    /// The group listed.
    pub group: EntityGroup,
    /// The rows.
    pub rows: Vec<EntitySummary>,
}

/// One record as a list row: the common fields of [`EntityRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntitySummary {
    /// The record's key.
    pub key: String,
    /// The record's address.
    pub urn: Option<Urn>,
    /// The record's revision.
    pub revision: u64,
    /// The effective status.
    pub status: Option<String>,
    /// The record's title.
    pub title: Option<String>,
    /// The key of the record this one is filed under.
    pub parent: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{EntityGroup, EntityListParams, EntityShowParams};

    #[test]
    fn entity_read_params_refuse_an_unknown_field_and_group() {
        let show = json!({"cwd": "/w", "group": "plan", "key": "PRV-0001"});
        let parsed: EntityShowParams = serde_json::from_value(show).unwrap();
        assert_eq!(parsed.group, EntityGroup::Plan);
        let extra = json!({"cwd": "/w", "group": "task", "key": "A-0001", "kinds": []});
        assert!(serde_json::from_value::<EntityShowParams>(extra).is_err());
        let unknown = json!({"cwd": "/w", "group": "event"});
        assert!(serde_json::from_value::<EntityListParams>(unknown).is_err());
        for group in EntityGroup::ALL {
            let wire = serde_json::to_value(group).unwrap();
            assert_eq!(wire, json!(group.as_str()));
        }
    }
}
