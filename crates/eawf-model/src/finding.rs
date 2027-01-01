//! The Finding record: one format for the findings of both verify lenses,
//! audit and review, kept in the local log.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::keys::{CriterionKey, FindingKey, TaskKey};
use crate::rows::RepoPath;
use crate::seal::Outcome;

/// The verify lens that raised a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingLens {
    /// Is each declared criterion met, with evidence.
    Audit,
    /// Is the change sound.
    Review,
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// A declared criterion is not met.
    UnmetCriterion,
    /// The change is wrong.
    Defect,
    /// The change works but is poorly made.
    Quality,
    /// The change does more or less than its declared scope.
    ScopeDrift,
    /// The change's design is unsound.
    Design,
}

/// How much a finding weighs; a `minor` finding never blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    /// Blocks the landing until fixed.
    Blocking,
    /// Must be fixed or answered.
    Major,
    /// Becomes a deferred draft backlog Task.
    Minor,
}

/// What became of a finding. Only an `open` finding moves, to any of the
/// other four.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingDisposition {
    /// Not dealt with yet.
    Open,
    /// Fixed by a commit.
    Fixed,
    /// Answered as not a defect.
    Rebutted,
    /// Moved to the backlog.
    Deferred,
    /// Handed to the operator.
    Escalated,
}

impl FindingDisposition {
    /// Returns whether a finding may move from `self` to `to`.
    #[must_use]
    pub fn has_edge(self, to: Self) -> bool {
        self == Self::Open && to != Self::Open
    }
}

/// One finding of an audit or a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    /// The finding's id, also the value of the `Finding:` trailer of its
    /// fix commit.
    pub id: FindingKey,
    /// The lens that raised it.
    pub lens: FindingLens,
    /// The unmet criterion, set when the finding is one.
    pub criterion_id: Option<CriterionKey>,
    /// The rule the finding breaches, such as `eawf.scope`, taken from the
    /// rule projection the verifying Run received; `None` when it names no
    /// rule.
    pub rule_id: Option<String>,
    /// What it is about.
    pub kind: FindingKind,
    /// How much it weighs.
    pub severity: FindingSeverity,
    /// The repository-relative paths where it is.
    pub paths: Vec<String>,
    /// A command and its exit status, or a file and line.
    pub evidence: String,
    /// What became of it.
    pub disposition: FindingDisposition,
    /// The tree hash of the fix commit, set when it is `fixed`.
    pub fix_commit_tree: Option<String>,
}

/// What an auditor says of one Batch: the JSON object its report carries as
/// the summary. The hub decides the verdict from it, so it names none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditVerdict {
    /// One entry for each criterion of each Task.
    pub criteria: Vec<AuditedCriterion>,
    /// What else is wrong with the work.
    pub findings: Vec<AuditFinding>,
}

/// What an auditor found about one criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditedCriterion {
    /// The Task that declares the criterion.
    pub task: TaskKey,
    /// The criterion's id in that Task.
    pub criterion: CriterionKey,
    /// Whether it is met.
    pub outcome: Outcome,
    /// A command and its exit status, or a file and line; `None` when there
    /// is nothing to show.
    pub evidence: Option<String>,
}

/// One thing an auditor found wrong, before the hub numbers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditFinding {
    /// The Task it is about; `None` when it is about the Batch as a whole.
    pub task: Option<TaskKey>,
    /// The criterion of that Task it is about, where it is about one.
    pub criterion: Option<CriterionKey>,
    /// What it is about.
    pub kind: FindingKind,
    /// How much it weighs.
    pub severity: FindingSeverity,
    /// The paths where it is.
    pub paths: Vec<RepoPath>,
    /// A command and its exit status, or a file and line.
    pub evidence: String,
}
