//! The local entity rows the store writes: one row per Track, Milestone,
//! Batch, Task and PlanRevision, and the `criterion.evidence` record that
//! cites an evidence file by its digest. Each row holds only the local
//! fields of its entity; the committed and derived fields live elsewhere.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::keys::{
    BatchKey, CriterionKey, Digest, MilestoneKey, PlanRevisionKey, TaskKey, TrackKey,
};
use crate::kind::{DeclaredKind, TaskOrigin};
use crate::plan::EffortBucket;
use crate::seal::FormError;
use crate::status::{
    BatchStatus, Lifecycle, MilestoneStatus, PlanRevisionStatus, TaskStatus, TrackStatus,
};

/// The rule of [`RepoPath`] a refused path breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RepoPathRule {
    /// The path is empty.
    Empty,
    /// The path starts with `/`.
    Absolute,
    /// The path starts with a Windows drive, such as `C:`.
    DrivePath,
    /// A segment of the path is `..`.
    ParentSegment,
    /// The path contains `\`.
    Backslash,
}

impl RepoPathRule {
    const fn reason(self) -> &'static str {
        match self {
            Self::Empty => "it is empty",
            Self::Absolute => "it starts with /",
            Self::DrivePath => "it starts with a drive letter",
            Self::ParentSegment => "it has a .. segment",
            Self::Backslash => "it contains a backslash",
        }
    }
}

/// A string refused as a [`RepoPath`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not a repository-relative path: {}", rule.reason())]
pub struct RepoPathError {
    /// The rule the string breaks.
    pub rule: RepoPathRule,
    /// The refused string.
    pub value: String,
}

/// A repository-relative path with `/` separators; a directory ends with
/// `/`. It cannot leave the repository, so a write claim or an evidence
/// citation names the same file on every platform.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct RepoPath(String);

impl RepoPath {
    /// Returns the path as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoPath {
    type Error = RepoPathError;

    /// Accepts `value` when it is a non-empty relative path with `/`
    /// separators and no `..` segment.
    ///
    /// # Errors
    ///
    /// Returns a [`RepoPathError`] naming the first rule `value` breaks.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let rule = if value.is_empty() {
            Some(RepoPathRule::Empty)
        } else if value.starts_with('/') {
            Some(RepoPathRule::Absolute)
        } else if matches!(value.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()) {
            Some(RepoPathRule::DrivePath)
        } else if value.contains('\\') {
            Some(RepoPathRule::Backslash)
        } else if value.split('/').any(|segment| segment == "..") {
            Some(RepoPathRule::ParentSegment)
        } else {
            None
        };
        match rule {
            Some(rule) => Err(RepoPathError { rule, value }),
            None => Ok(Self(value)),
        }
    }
}

impl FromStr for RepoPath {
    type Err = RepoPathError;

    /// Parses `value` as a repository-relative path.
    ///
    /// # Errors
    ///
    /// Returns a [`RepoPathError`] naming the first rule `value` breaks.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<RepoPath> for String {
    fn from(path: RepoPath) -> Self {
        path.0
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A git object id: 40 lowercase hex digits, or 64 in a SHA-256
/// repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct ObjectId(String);

impl ObjectId {
    /// Returns the id as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ObjectId {
    type Error = FormError;

    /// Accepts `value` when it is 40 or 64 lowercase hex digits.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] naming the expected form otherwise.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let hex = value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if hex && matches!(value.len(), 40 | 64) {
            Ok(Self(value))
        } else {
            Err(FormError {
                what: "a git object id of 40 or 64 lowercase hex digits",
                value,
            })
        }
    }
}

impl From<ObjectId> for String {
    fn from(id: ObjectId) -> Self {
        id.0
    }
}

/// The local row of a Track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackRow {
    /// The Track's key.
    pub key: TrackKey,
    /// The Track's name.
    pub name: String,
    /// The Track's status.
    pub status: TrackStatus,
}

/// A Milestone status the store may write: PLANNED, ACTIVE, SEALED or
/// CANCELLED. ACCEPTED and RELEASED are derived from git and the hosting
/// service, so a row carrying one is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "MilestoneStatus", into = "MilestoneStatus")]
pub struct StoredMilestoneStatus(MilestoneStatus);

/// A derived Milestone status offered for storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Milestone status {} is derived from git and the hosting service and is never stored", .0.as_str())]
pub struct DerivedMilestoneStatus(pub MilestoneStatus);

impl TryFrom<MilestoneStatus> for StoredMilestoneStatus {
    type Error = DerivedMilestoneStatus;

    /// Accepts every Milestone status but the derived ones.
    ///
    /// # Errors
    ///
    /// Returns [`DerivedMilestoneStatus`] for ACCEPTED and RELEASED.
    fn try_from(status: MilestoneStatus) -> Result<Self, Self::Error> {
        match status {
            MilestoneStatus::Accepted | MilestoneStatus::Released => {
                Err(DerivedMilestoneStatus(status))
            }
            MilestoneStatus::Planned
            | MilestoneStatus::Active
            | MilestoneStatus::Sealed
            | MilestoneStatus::Cancelled => Ok(Self(status)),
        }
    }
}

impl From<StoredMilestoneStatus> for MilestoneStatus {
    fn from(status: StoredMilestoneStatus) -> Self {
        status.0
    }
}

/// The local row of a Milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneRow {
    /// The Milestone's key.
    pub key: MilestoneKey,
    /// The Track it belongs to.
    pub track: TrackKey,
    /// The Milestone's title.
    pub title: String,
    /// The Milestone's long-form purpose.
    pub description: String,
    /// The Milestone's stored status.
    pub status: StoredMilestoneStatus,
    /// The short name of the branch its work lands on, set when it is
    /// activated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit `branch` stood at when it was activated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ObjectId>,
}

/// The local row of a Batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchRow {
    /// The Batch's key.
    pub key: BatchKey,
    /// The Milestone it belongs to.
    pub milestone: MilestoneKey,
    /// The Batch's status.
    pub status: BatchStatus,
    /// What the Batch delivers; `None` when no one titled it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One declared criterion of a Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskCriterion {
    /// The criterion's id, unique inside its Task.
    pub id: CriterionKey,
    /// What the criterion requires.
    pub text: String,
    /// The ids of the Task's gates that prove it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_ids: Vec<String>,
}

/// A gate command line without a program to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a gate's argv is empty: it names the program first, then its arguments")]
pub struct EmptyArgv;

/// The command line of a gate, program first; never empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
#[schemars(extend("minItems" = 1))]
pub struct GateArgv(Vec<String>);

impl GateArgv {
    /// Returns the program and its arguments.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

impl TryFrom<Vec<String>> for GateArgv {
    type Error = EmptyArgv;

    /// Accepts `argv` when it names a program.
    ///
    /// # Errors
    ///
    /// Returns [`EmptyArgv`] for an empty list.
    fn try_from(argv: Vec<String>) -> Result<Self, Self::Error> {
        if argv.is_empty() {
            Err(EmptyArgv)
        } else {
            Ok(Self(argv))
        }
    }
}

impl From<GateArgv> for Vec<String> {
    fn from(argv: GateArgv) -> Self {
        argv.0
    }
}

/// One gate of a Task: a command whose exit status proves the criteria
/// that name its id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskGate {
    /// The id criteria list in `gate_ids`.
    pub id: String,
    /// The command line, run without a shell.
    pub argv: GateArgv,
}

/// The local row of a Task. It declares a kind, or `origin: "legacy"` on a
/// Task imported from 0.7.4, never both and never neither: the default
/// kind applies to a plan that names none, and the store writes the
/// resolved value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "TaskRowWire", into = "TaskRowWire")]
pub struct TaskRow {
    /// The Task's key.
    pub key: TaskKey,
    /// The Task's title.
    pub title: String,
    /// The Task's kind, or legacy; the wire carries it as `kind` or
    /// `origin`.
    pub kind: DeclaredKind,
    /// Why the Task exists.
    pub intent: String,
    /// The Task's declared criteria.
    pub criteria: Vec<TaskCriterion>,
    /// The paths the Task may write.
    pub write_claims: Vec<RepoPath>,
    /// The effort bucket the Task is sized at, which its Run's route
    /// selector matches; `None` for a Task created without one.
    pub effort_bucket: Option<EffortBucket>,
    /// The Batch the Task belongs to; `None` for a Task no plan bound.
    pub batch: Option<BatchKey>,
    /// The Tasks that must be COMPLETED before this one starts.
    pub depends_on: Vec<TaskKey>,
    /// The gates the Task's criteria name.
    pub gates: Vec<TaskGate>,
    /// Whether the Task runs only while no other Task of its Milestone
    /// does.
    pub exclusive: bool,
    /// The Task's status.
    pub status: TaskStatus,
}

/// The wire form of [`TaskRow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskRowWire {
    key: TaskKey,
    title: String,
    kind: Option<String>,
    origin: Option<TaskOrigin>,
    intent: String,
    criteria: Vec<TaskCriterion>,
    write_claims: Vec<RepoPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_bucket: Option<EffortBucket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<BatchKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<TaskKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    gates: Vec<TaskGate>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    exclusive: bool,
    status: TaskStatus,
}

/// A Task row whose `kind` and `origin` do not resolve.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskRowError {
    /// The row carries neither a kind nor `origin: "legacy"`.
    #[error("Task row {0} carries neither kind nor origin legacy; it carries one")]
    NoKind(TaskKey),
    /// The kind is unknown, or the row carries both a kind and an origin.
    #[error("{}", .0.message)]
    Kind(DomainError),
}

impl TryFrom<TaskRowWire> for TaskRow {
    type Error = TaskRowError;

    fn try_from(wire: TaskRowWire) -> Result<Self, Self::Error> {
        if wire.kind.is_none() && wire.origin.is_none() {
            return Err(TaskRowError::NoKind(wire.key));
        }
        let kind = DeclaredKind::resolve(&wire.key, wire.kind.as_deref(), wire.origin)
            .map_err(TaskRowError::Kind)?;
        Ok(Self {
            key: wire.key,
            title: wire.title,
            kind,
            intent: wire.intent,
            criteria: wire.criteria,
            write_claims: wire.write_claims,
            effort_bucket: wire.effort_bucket,
            batch: wire.batch,
            depends_on: wire.depends_on,
            gates: wire.gates,
            exclusive: wire.exclusive,
            status: wire.status,
        })
    }
}

impl From<TaskRow> for TaskRowWire {
    fn from(row: TaskRow) -> Self {
        let (kind, origin) = match row.kind {
            DeclaredKind::Kind(kind) => (Some(kind.as_str().to_owned()), None),
            DeclaredKind::Legacy => (None, Some(TaskOrigin::Legacy)),
        };
        Self {
            key: row.key,
            title: row.title,
            kind,
            origin,
            intent: row.intent,
            criteria: row.criteria,
            write_claims: row.write_claims,
            effort_bucket: row.effort_bucket,
            batch: row.batch,
            depends_on: row.depends_on,
            gates: row.gates,
            exclusive: row.exclusive,
            status: row.status,
        }
    }
}

/// A body kept in the blob store, cited by its digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlobRef {
    /// The digest of the body, which names its blob file.
    pub blob: Digest,
    /// The body's length in bytes.
    pub bytes: u64,
}

/// The local row of a PlanRevision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanRevisionRow {
    /// The PlanRevision's key.
    pub key: PlanRevisionKey,
    /// The Milestone it plans.
    pub milestone: MilestoneKey,
    /// The PlanRevision's status.
    pub status: PlanRevisionStatus,
    /// The revision's body, kept as a blob.
    pub body: BlobRef,
}

/// A `criterion.evidence` record: a Task criterion cites an evidence file
/// by its path and digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriterionEvidence {
    /// The Task whose criterion cites the file.
    pub task: TaskKey,
    /// The citing criterion.
    pub criterion: CriterionKey,
    /// The evidence file.
    pub path: RepoPath,
    /// The digest of the evidence file.
    pub sha256: Digest,
}
