//! The closed set of Task kinds and the rule that ties a Task's `kind` to
//! its `origin`: a Task created by eawf carries one kind, `feature` when
//! the planner names none, and a Task imported from 0.7.4 carries
//! `origin: "legacy"` and no kind, because 0.7.4 Tasks have none.
//!
//! A record keeps `kind` as written on its wire form and resolves it
//! through [`DeclaredKind::resolve`], because the refusal of an unknown
//! kind names the Task, which a field deserializer cannot see.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{DomainError, ErrorCode};
use crate::keys::TaskKey;

/// The kind of a Task. A new value is a store format change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Adds or changes behaviour; the kind of a Task whose planner names
    /// none.
    #[default]
    Feature,
    /// Repairs a defect recorded in a backlog row.
    Fix,
    /// A study planned inside a Milestone, whose output is a brief, not
    /// code.
    Research,
    /// Changes documentation only.
    Docs,
    /// Build, dependency, CI or tooling upkeep with no behaviour change.
    Chore,
}

impl TaskKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Feature,
        Self::Fix,
        Self::Research,
        Self::Docs,
        Self::Chore,
    ];

    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feature => "feature",
            Self::Fix => "fix",
            Self::Research => "research",
            Self::Docs => "docs",
            Self::Chore => "chore",
        }
    }

    /// Parses the `kind` written on the Task `task`.
    ///
    /// # Errors
    ///
    /// Returns a `task_kind_unknown` refusal naming the Task and the value
    /// when `value` is outside the closed set.
    pub fn parse(task: &TaskKey, value: &str) -> Result<Self, DomainError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| DomainError {
                code: ErrorCode::TaskKindUnknown,
                message: format!(
                    "task_kind_unknown: {task} kind {value}; expected feature, fix, research, docs or chore"
                ),
                entity_ref: Some(task.to_string()),
                guard: None,
                remediation: "set kind to feature, fix, research, docs or chore".to_owned(),
            })
    }
}

/// The `origin` of a Task record, written only on a Task imported from
/// 0.7.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskOrigin {
    /// Imported from a 0.7.4 store.
    Legacy,
}

/// What a Task record declares about its kind once resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclaredKind {
    /// A Task created by eawf, with its kind.
    Kind(TaskKind),
    /// A Task imported from 0.7.4, which has no kind.
    Legacy,
}

impl DeclaredKind {
    /// Resolves the `kind` and `origin` fields of the Task record `task`:
    /// an omitted kind is [`TaskKind::Feature`], and `origin: "legacy"`
    /// stands in place of a kind.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal when the record carries
    /// both `origin: "legacy"` and a kind, and the `task_kind_unknown`
    /// refusal of [`TaskKind::parse`] when the kind is outside the closed
    /// set.
    pub fn resolve(
        task: &TaskKey,
        kind: Option<&str>,
        origin: Option<TaskOrigin>,
    ) -> Result<Self, DomainError> {
        match (kind, origin) {
            (Some(kind), Some(TaskOrigin::Legacy)) => Err(DomainError {
                code: ErrorCode::SchemaValidationFailed,
                message: format!(
                    "{task}: a Task of origin legacy carries no kind, but kind {kind} is set"
                ),
                entity_ref: Some(task.to_string()),
                guard: None,
                remediation: "remove kind or origin from the Task record".to_owned(),
            }),
            (None, Some(TaskOrigin::Legacy)) => Ok(Self::Legacy),
            (Some(kind), None) => TaskKind::parse(task, kind).map(Self::Kind),
            (None, None) => Ok(Self::Kind(TaskKind::default())),
        }
    }
}
