//! The one constructor of entity URNs. Every URN is built by [`Urn::new`]
//! and printed by its `Display`, and two URNs compare as parsed values, so
//! two spellings of one reference are one value.
//!
//! Accepted forms:
//!
//! - `eawf://<workspace>/<project>/<repository>/<kind>/<key>`, the
//!   five-slot form;
//! - `eawf://<project>/<kind>/<key>`, the collapsed form, whose one code
//!   fills all three container slots;
//! - `eawf://<CODE>`, a repository;
//! - `urn:eawf:job:<JOB-NNNN>`, a skill job;
//! - `urn:eawf:setting:<leaf>`, a configuration leaf.
//!
//! An entity URN prints in the collapsed form when its three container
//! slots are equal, and in the five-slot form otherwise; a URN read by
//! [`Urn::verbatim`] prints as it was read instead.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ErrorCode;
use crate::keys::{
    BatchKey, DecisionKey, JobKey, KeyError, KeyKind, MilestoneKey, PlanRevisionKey, ProjectCode,
    QuestionKey, QuestionSetKey, RunKey, SettingLeaf, TaskKey, TrackKey,
};

const SCHEME: &str = "eawf://";
const JOB_PREFIX: &str = "urn:eawf:job:";
const SETTING_PREFIX: &str = "urn:eawf:setting:";

/// The key an entity URN addresses; the variant is the URN's kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EntityKey {
    /// Kind `track`.
    Track(TrackKey),
    /// Kind `milestone`.
    Milestone(MilestoneKey),
    /// Kind `batch`.
    Batch(BatchKey),
    /// Kind `task`.
    Task(TaskKey),
    /// Kind `run`.
    Run(RunKey),
    /// Kind `plan-revision`.
    PlanRevision(PlanRevisionKey),
    /// Kind `decision`.
    Decision(DecisionKey),
    /// Kind `question`.
    Question(QuestionKey),
    /// Kind `question-set`.
    QuestionSet(QuestionSetKey),
}

impl EntityKey {
    /// Parses the kind and key segments of an entity URN.
    fn parse(urn: &str, kind: &str, key: &str) -> Result<Self, UrnError> {
        let entity = match kind {
            "track" => Self::Track(key.parse()?),
            "milestone" => Self::Milestone(key.parse()?),
            "batch" => Self::Batch(key.parse()?),
            "task" => Self::Task(key.parse()?),
            "run" => Self::Run(key.parse()?),
            "plan-revision" => Self::PlanRevision(key.parse()?),
            "decision" => Self::Decision(key.parse()?),
            "question" => Self::Question(key.parse()?),
            "question-set" => Self::QuestionSet(key.parse()?),
            _ => {
                return Err(UrnError::malformed(
                    urn,
                    "the kind is not one of the nine URN kinds",
                ));
            }
        };
        Ok(entity)
    }

    /// Returns the kind segment.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Track(_) => "track",
            Self::Milestone(_) => "milestone",
            Self::Batch(_) => "batch",
            Self::Task(_) => "task",
            Self::Run(_) => "run",
            Self::PlanRevision(_) => "plan-revision",
            Self::Decision(_) => "decision",
            Self::Question(_) => "question",
            Self::QuestionSet(_) => "question-set",
        }
    }
}

impl fmt::Display for EntityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Track(key) => key.fmt(f),
            Self::Milestone(key) => key.fmt(f),
            Self::Batch(key) => key.fmt(f),
            Self::Task(key) => key.fmt(f),
            Self::Run(key) => key.fmt(f),
            Self::PlanRevision(key) => key.fmt(f),
            Self::Decision(key) => key.fmt(f),
            Self::Question(key) => key.fmt(f),
            Self::QuestionSet(key) => key.fmt(f),
        }
    }
}

/// What a URN addresses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UrnTarget {
    /// An entity of a repository.
    Entity {
        /// The workspace slot.
        workspace: ProjectCode,
        /// The project slot; a Task key carries this code.
        project: ProjectCode,
        /// The repository slot.
        repository: ProjectCode,
        /// The addressed key.
        key: EntityKey,
    },
    /// A repository, by its code.
    Repository(ProjectCode),
    /// A skill job, local to its repository.
    Job(JobKey),
    /// A configuration leaf.
    Setting(SettingLeaf),
}

/// A parsed URN. Equality and hashing use the parsed value, so the
/// collapsed and the five-slot spelling of one entity are equal.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct Urn {
    target: UrnTarget,
    /// The spelling [`Urn::verbatim`] read, which prints in place of the
    /// canonical one.
    spelling: Option<String>,
}

impl PartialEq for Urn {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
    }
}

impl Eq for Urn {}

impl Hash for Urn {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.target.hash(state);
    }
}

/// A string or target that is not a URN.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrnError {
    /// The string matches none of the URN forms.
    #[error("{urn:?} is not an eawf URN: {reason}")]
    Malformed {
        /// The refused string.
        urn: String,
        /// Which part does not fit.
        reason: &'static str,
    },
    /// The key does not have the shape of the kind it is addressed as, or a
    /// Task key carries another project's code.
    #[error("{key:?} is not a {kind} key of this URN: expected {}", kind.grammar())]
    KindMismatch {
        /// The kind the URN addresses.
        kind: KeyKind,
        /// The refused key.
        key: String,
    },
}

impl UrnError {
    fn malformed(urn: &str, reason: &'static str) -> Self {
        Self::Malformed {
            urn: urn.to_owned(),
            reason,
        }
    }

    /// Returns the refusal code: `identity_kind_mismatch` for a key of the
    /// wrong kind, `schema_validation_failed` for any other malformed URN.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Malformed { .. } => ErrorCode::SchemaValidationFailed,
            Self::KindMismatch { .. } => ErrorCode::IdentityKindMismatch,
        }
    }
}

impl From<KeyError> for UrnError {
    fn from(error: KeyError) -> Self {
        Self::KindMismatch {
            kind: error.kind,
            key: error.value,
        }
    }
}

impl Urn {
    /// Builds the URN of `target`.
    ///
    /// # Errors
    ///
    /// Returns [`UrnError::KindMismatch`] for a Task key whose project code
    /// is not the project slot.
    pub fn new(target: UrnTarget) -> Result<Self, UrnError> {
        if let UrnTarget::Entity {
            project,
            key: EntityKey::Task(task),
            ..
        } = &target
            && task.project() != project.as_str()
        {
            return Err(UrnError::KindMismatch {
                kind: KeyKind::Task,
                key: task.to_string(),
            });
        }
        Ok(Self {
            target,
            spelling: None,
        })
    }

    /// Parses `urn` and keeps its spelling, so a stored URN prints and
    /// serializes byte for byte as it was stored; it still equals every
    /// other spelling of its target.
    ///
    /// # Errors
    ///
    /// As [`Urn::from_str`].
    pub fn verbatim(urn: &str) -> Result<Self, UrnError> {
        let parsed: Self = urn.parse()?;
        Ok(Self {
            spelling: Some(urn.to_owned()),
            ..parsed
        })
    }
}

/// Parses a container slot.
fn container(urn: &str, segment: &str) -> Result<ProjectCode, UrnError> {
    segment
        .parse()
        .map_err(|_| UrnError::malformed(urn, "a container slot is not a project code"))
}

impl FromStr for Urn {
    type Err = UrnError;

    /// Parses any of the five URN forms.
    ///
    /// # Errors
    ///
    /// Returns [`UrnError::KindMismatch`] when the key does not match its
    /// kind, and [`UrnError::Malformed`] for any other string that is not a
    /// URN, the reserved `_` repository slot of 0.7.4 included.
    fn from_str(urn: &str) -> Result<Self, Self::Err> {
        if let Some(key) = urn.strip_prefix(JOB_PREFIX) {
            return Self::new(UrnTarget::Job(key.parse()?));
        }
        if let Some(leaf) = urn.strip_prefix(SETTING_PREFIX) {
            return Self::new(UrnTarget::Setting(leaf.parse()?));
        }
        let Some(path) = urn.strip_prefix(SCHEME) else {
            return Err(UrnError::malformed(
                urn,
                "it starts with none of eawf://, urn:eawf:job: and urn:eawf:setting:",
            ));
        };
        let segments: Vec<&str> = path.split('/').collect();
        let target = match segments.as_slice() {
            [code] => UrnTarget::Repository(container(urn, code)?),
            [code, kind, key] => {
                let code = container(urn, code)?;
                UrnTarget::Entity {
                    workspace: code.clone(),
                    project: code.clone(),
                    repository: code,
                    key: EntityKey::parse(urn, kind, key)?,
                }
            }
            [workspace, project, repository, kind, key] => UrnTarget::Entity {
                workspace: container(urn, workspace)?,
                project: container(urn, project)?,
                repository: container(urn, repository)?,
                key: EntityKey::parse(urn, kind, key)?,
            },
            _ => {
                return Err(UrnError::malformed(
                    urn,
                    "it has neither 1, 3 nor 5 path segments",
                ));
            }
        };
        Self::new(target)
    }
}

impl TryFrom<String> for Urn {
    type Error = UrnError;

    /// Parses `value` as a URN.
    ///
    /// # Errors
    ///
    /// As [`Urn::from_str`].
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Urn> for String {
    fn from(urn: Urn) -> Self {
        urn.to_string()
    }
}

impl fmt::Display for Urn {
    /// Prints the spelling [`Urn::verbatim`] read, else the canonical one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(spelling) = &self.spelling {
            return f.write_str(spelling);
        }
        match &self.target {
            UrnTarget::Entity {
                workspace,
                project,
                repository,
                key,
            } => {
                if workspace == project && project == repository {
                    write!(f, "{SCHEME}{project}/{}/{key}", key.kind())
                } else {
                    write!(
                        f,
                        "{SCHEME}{workspace}/{project}/{repository}/{}/{key}",
                        key.kind()
                    )
                }
            }
            UrnTarget::Repository(code) => write!(f, "{SCHEME}{code}"),
            UrnTarget::Job(key) => write!(f, "{JOB_PREFIX}{key}"),
            UrnTarget::Setting(leaf) => write!(f, "{SETTING_PREFIX}{leaf}"),
        }
    }
}

/// Returns whether an answer whose subject is `answer_subject` approves
/// `candidate`: true only when both name one entity, whichever spelling
/// each was read in.
#[must_use]
pub fn approves(answer_subject: &Urn, candidate: &Urn) -> bool {
    answer_subject == candidate
}

/// Returns whether `member`, a release membership reference of eawf 0.7.4,
/// names Milestone `key` of the project `code`.
///
/// The reference is read in the 0.7.4 form, not parsed as a [`Urn`]: it
/// starts with `eawf://`, anything from its first `#` on is ignored, and it
/// ends in the segments `milestone/<key>`. It names the project when its
/// first segment is `code` or one of its segments is `PRJ-<code>`; the
/// other slots may hold anything, a `_` slot or a code too long for a
/// [`ProjectCode`] included.
#[must_use]
pub fn legacy_member_names_milestone(member: &str, key: &str, code: &str) -> bool {
    let Some(path) = member.strip_prefix(SCHEME) else {
        return false;
    };
    let path = path.split('#').next().unwrap_or(path);
    let segments: Vec<&str> = path.split('/').collect();
    let project = segments.first() == Some(&code)
        || segments
            .iter()
            .any(|segment| segment.strip_prefix("PRJ-") == Some(code));
    project && segments.ends_with(&["milestone", key])
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash as _, Hasher as _};

    use super::{Urn, UrnError, legacy_member_names_milestone};

    fn hash_of(urn: &Urn) -> u64 {
        let mut hasher = DefaultHasher::new();
        urn.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn urn_verbatim_round_trips_a_stored_spelling_byte_for_byte() {
        for stored in [
            "eawf://ABC/ABC/ABC/task/ABC-0141",
            "eawf://ABC/task/ABC-0141",
            "eawf://WS/ABC/ABC/task/ABC-0141",
            "eawf://ABC",
            "urn:eawf:job:JOB-0007",
        ] {
            let urn = Urn::verbatim(stored).unwrap();
            assert_eq!(urn.to_string(), stored);
            assert_eq!(serde_json::to_value(&urn).unwrap(), stored);
            let canonical: Urn = stored.parse().unwrap();
            assert_eq!(urn, canonical, "{stored}");
            assert_eq!(hash_of(&urn), hash_of(&canonical), "{stored}");
        }
        let collapsed: Urn = "eawf://ABC/ABC/ABC/task/ABC-0141".parse().unwrap();
        assert_eq!(collapsed.to_string(), "eawf://ABC/task/ABC-0141");
    }

    #[test]
    fn urn_verbatim_refuses_what_parsing_refuses() {
        for refused in [
            "",
            "eawf://ABC/ABC/_/task/ABC-0141",
            "eawf://ABC/task/ABC-0141/",
        ] {
            assert!(
                matches!(Urn::verbatim(refused), Err(UrnError::Malformed { .. })),
                "{refused}"
            );
        }
        assert!(matches!(
            Urn::verbatim("eawf://ABC/task/MLS-0001"),
            Err(UrnError::KindMismatch { .. })
        ));
    }

    #[test]
    fn legacy_member_names_milestone_by_first_segment_code() {
        assert!(legacy_member_names_milestone(
            "eawf://ABC/milestone/MLS-0001",
            "MLS-0001",
            "ABC"
        ));
    }

    #[test]
    fn legacy_member_names_milestone_by_prj_segment_with_any_other_slots() {
        assert!(legacy_member_names_milestone(
            "eawf://WSP-ABC/PRJ-ABC/REP-ABC/milestone/MLS-0001",
            "MLS-0001",
            "ABC"
        ));
        assert!(legacy_member_names_milestone(
            "eawf://WSP-X/PRJ-ABC/_/milestone/MLS-0001",
            "MLS-0001",
            "ABC"
        ));
    }

    #[test]
    fn legacy_member_names_milestone_with_a_code_too_long_for_a_slot() {
        assert!(legacy_member_names_milestone(
            "eawf://WSP-LONGPROJECTCODE/PRJ-LONGPROJECTCODE/REP-LONGPROJECTCODE/milestone/MLS-0001",
            "MLS-0001",
            "LONGPROJECTCODE"
        ));
    }

    #[test]
    fn legacy_member_names_milestone_ignores_the_fragment() {
        assert!(legacy_member_names_milestone(
            "eawf://ABC/milestone/MLS-0001#delivered",
            "MLS-0001",
            "ABC"
        ));
    }

    #[test]
    fn legacy_member_names_milestone_refuses_another_key_project_or_scheme() {
        for (member, key, code) in [
            ("eawf://ABC/milestone/MLS-0002", "MLS-0001", "ABC"),
            ("eawf://XYZ/milestone/MLS-0001", "MLS-0001", "ABC"),
            (
                "eawf://WSP-ABC/PRJ-XYZ/REP-ABC/milestone/MLS-0001",
                "MLS-0001",
                "ABC",
            ),
            ("eawf://ABC/batch/MLS-0001", "MLS-0001", "ABC"),
            ("urn:eawf:job:ABC/milestone/MLS-0001", "MLS-0001", "ABC"),
            ("", "MLS-0001", "ABC"),
        ] {
            assert!(
                !legacy_member_names_milestone(member, key, code),
                "{member}"
            );
        }
    }
}
