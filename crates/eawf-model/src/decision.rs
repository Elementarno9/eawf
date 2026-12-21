//! The Decision row: one line of `.ea/state/decisions.jsonl`. A row
//! carries no digest and no `format` field; the importer may write an
//! empty ruling and a bare `operator`, because most legacy Decisions carry
//! no text and none names a principal.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{DomainError, ErrorCode};
use crate::keys::{DecisionKey, OperatorKey};
use crate::seal::{
    ApprovalBy, ByError, SettingAnswer, UtcTimestamp, refuse_digests, schema_refusal,
    to_spaced_json,
};

/// The longest title, in characters.
pub const TITLE_MAX: usize = 72;

/// The longest ruling, in characters: room for the longest legacy ruling.
const RULING_MAX: usize = 1_000;

/// Who writes a Decision row, which decides the rules it meets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowOrigin {
    /// The 0.7.4 importer, copying a legacy Decision.
    Importer,
    /// The hub, sealing a Decision made in this repository.
    Hub,
}

/// Who decided.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub enum DecisionBy {
    /// `operator:<principal>`.
    Operator(OperatorKey),
    /// `setting:<leaf>=<value>`.
    Setting(SettingAnswer),
    /// `operator` alone, admitted only on a row the importer wrote.
    LegacyOperator,
}

impl TryFrom<String> for DecisionBy {
    type Error = ByError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "operator" {
            return Ok(Self::LegacyOperator);
        }
        match ApprovalBy::parse(&value) {
            Some(ApprovalBy::Operator(principal)) => Ok(Self::Operator(principal)),
            Some(ApprovalBy::Setting(answer)) => Ok(Self::Setting(answer)),
            Some(ApprovalBy::Window(_) | ApprovalBy::HostMerge) | None => Err(ByError {
                expected: "operator:<principal> or setting:<leaf>=<value>",
                value,
            }),
        }
    }
}

impl From<DecisionBy> for String {
    fn from(by: DecisionBy) -> Self {
        by.to_string()
    }
}

impl fmt::Display for DecisionBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operator(principal) => write!(f, "operator:{principal}"),
            Self::Setting(answer) => write!(f, "setting:{answer}"),
            Self::LegacyOperator => f.write_str("operator"),
        }
    }
}

/// One Decision. A key named in `supersedes` is superseded; no status is
/// stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionRow {
    /// The Decision's key.
    pub key: DecisionKey,
    /// When it was ratified.
    pub at: UtcTimestamp,
    /// An imperative noun phrase of at most 72 characters.
    pub title: String,
    /// The decision itself, at most 1,000 characters.
    pub ruling: String,
    /// The Decisions this one supersedes.
    pub supersedes: Vec<DecisionKey>,
    /// Who decided.
    pub by: DecisionBy,
}

impl DecisionRow {
    /// Parses one line of `decisions.jsonl` written by `origin`.
    ///
    /// # Errors
    ///
    /// Returns the refusal of [`DecisionRow::to_line`], or a
    /// `schema_validation_failed` refusal when `line` breaks the closed
    /// model, such as a `format` field.
    pub fn parse(line: &str, origin: RowOrigin) -> Result<Self, DomainError> {
        let row: Self =
            serde_json::from_str(line).map_err(|e| schema_refusal("Decision row", e))?;
        row.validate(origin)?;
        Ok(row)
    }

    /// Renders the row as one line of `decisions.jsonl` written by
    /// `origin`, without the line end.
    ///
    /// # Errors
    ///
    /// Returns `ruling_too_long` when the ruling exceeds 1,000 characters,
    /// `ruling_empty` when the hub writes an empty ruling, and
    /// `schema_validation_failed` when the title exceeds 72 characters,
    /// the hub writes a bare `operator`, a setting answer has an empty
    /// value, or a string value holds a digest.
    pub fn to_line(&self, origin: RowOrigin) -> Result<String, DomainError> {
        self.validate(origin)?;
        to_spaced_json(self).map_err(|e| schema_refusal(&self.subject(), e))
    }

    fn validate(&self, origin: RowOrigin) -> Result<(), DomainError> {
        let subject = self.subject();
        let value = serde_json::to_value(self).map_err(|e| schema_refusal(&subject, e))?;
        // Reading the value back applies the `by` forms a typed value can
        // still break, such as a setting answer with an empty value.
        serde_json::from_value::<Self>(value.clone()).map_err(|e| schema_refusal(&subject, e))?;
        let title = self.title.chars().count();
        if title > TITLE_MAX {
            return Err(schema_refusal(
                &subject,
                format!("title has {title} characters; at most {TITLE_MAX}"),
            ));
        }
        let ruling = self.ruling.chars().count();
        if ruling > RULING_MAX {
            return Err(self.ruling_refusal(
                ErrorCode::RulingTooLong,
                format!("ruling_too_long: {} {ruling} characters", self.key),
                "shorten the ruling to 1,000 characters and keep the rationale in the local log",
            ));
        }
        if origin == RowOrigin::Hub {
            if ruling == 0 {
                return Err(self.ruling_refusal(
                    ErrorCode::RulingEmpty,
                    format!("ruling_empty: {}", self.key),
                    "state the decision in the ruling",
                ));
            }
            if self.by == DecisionBy::LegacyOperator {
                return Err(schema_refusal(
                    &subject,
                    "by operator without a principal is admitted only on an imported row",
                ));
            }
        }
        refuse_digests(&subject, &value)
    }

    fn subject(&self) -> String {
        format!("Decision row {}", self.key)
    }

    fn ruling_refusal(&self, code: ErrorCode, message: String, remediation: &str) -> DomainError {
        DomainError {
            code,
            message,
            entity_ref: Some(self.key.to_string()),
            guard: None,
            remediation: remediation.to_owned(),
        }
    }
}
