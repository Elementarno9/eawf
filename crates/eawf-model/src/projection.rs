//! The request and answer of `projection.read`: one route of the closed
//! set, read at one cursor, as rows whose status is a truth field.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a projection names as the producer of its values: the 0.7.4
/// name, so a value compares equal across the two products.
pub const PRODUCER: &str = "eawf.kernel.projection";

/// Why a row's status reads as unknown.
pub const MISSING_STATUS_REASON: &str = "the stored row states no status";

/// The fact of a Run's row in `run.detail` that holds the last lines of its
/// worker's error output, read with the Run's key.
pub const ERROR_OUTPUT_FACT: &str = "error_output";

/// The parameters of `projection.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteReadParams {
    /// The route, one of the closed set of 25.
    pub route: String,
    /// The absolute working directory of the client.
    pub cwd: PathBuf,
    /// The project to read instead of the one `cwd` lies in.
    #[serde(default)]
    pub repo: Option<String>,
    /// The entity a detail route shows.
    #[serde(default)]
    pub key: Option<String>,
    /// The filter of the route's rows.
    #[serde(default)]
    pub filter: Option<String>,
    /// The most rows to answer.
    #[serde(default)]
    pub limit: Option<u32>,
    /// The window of a windowed route, read by that route's own type.
    #[serde(default)]
    pub window: Option<Value>,
}

/// One route's rows at one cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteProjection {
    /// The route the rows were gathered for.
    pub route: String,
    /// The `seq` of the last `state` record the rows were read through,
    /// `"0"` for a repository with none.
    pub cursor: String,
    /// The rows, by collection in render order, then by key.
    pub rows: Vec<ProjectionRow>,
}

/// One record a route renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectionRow {
    /// The record's key.
    pub key: String,
    /// The record's address; `None` for a key no URN kind spells.
    pub urn: Option<String>,
    /// The collection the record sits in.
    pub collection: String,
    /// The record's revision: its own, else one plus each continuation
    /// move of an imported record.
    pub revision: u64,
    /// The record's status, known or honestly missing.
    pub status: TruthField,
    /// The record's title; `None` when it states none.
    pub title: Option<String>,
    /// The key of the record this one is filed under.
    pub parent_key: Option<String>,
    /// The one principal a pending action is addressed to.
    pub assignee_ref: Option<String>,
    /// Why a suspended Run waits.
    pub suspension_reason: Option<String>,
    /// Further facts about the record, by name.
    pub facts: BTreeMap<String, String>,
}

/// One displayed value with the facts that make its rendering honest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TruthField {
    /// The value; `None` unless `state` is known.
    pub value: Option<String>,
    /// Whether the value is known.
    pub state: TruthState,
    /// How the value came to exist.
    pub truth_kind: TruthKind,
    /// The component that stated the value.
    pub producer: String,
    /// The record revision the value was read at.
    pub producer_revision: u64,
    /// When the fact happened, when known.
    pub occurred_at: Option<String>,
    /// When the projection received the fact, when known.
    pub received_at: Option<String>,
    /// How exactly the value is stated.
    pub precision: Precision,
    /// The quality of the measurement behind the value.
    pub measurement_quality: Precision,
    /// How current the value is.
    pub freshness: Freshness,
    /// The records the value rests on.
    pub provenance_refs: Vec<String>,
    /// Why the value is missing; set exactly when it is not known.
    pub missing_reason: Option<String>,
}

/// Whether a value is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TruthState {
    /// Stated by the record.
    Known,
    /// Not stated by the record.
    Unknown,
}

/// How a value came to exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TruthKind {
    /// Read as the record stores it.
    Stored,
}

/// How exactly a value is stated, and the quality of its measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Precision {
    /// Exactly as stored.
    Exact,
    /// No value to measure.
    Unavailable,
}

/// How current a value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Freshness {
    /// Read from the live index.
    Live,
}

impl TruthField {
    /// Returns a record's stored `status` at `revision`: known when it is
    /// a non-blank string, unknown with its reason otherwise; it rests on
    /// `urn` when the record has one.
    #[must_use]
    pub fn status(status: Option<&str>, urn: Option<&str>, revision: u64) -> Self {
        let value = status.filter(|text| !text.trim().is_empty());
        let precision = if value.is_some() {
            Precision::Exact
        } else {
            Precision::Unavailable
        };
        Self {
            value: value.map(str::to_owned),
            state: if value.is_some() {
                TruthState::Known
            } else {
                TruthState::Unknown
            },
            truth_kind: TruthKind::Stored,
            producer: PRODUCER.to_owned(),
            producer_revision: revision,
            occurred_at: None,
            received_at: None,
            precision,
            measurement_quality: precision,
            freshness: Freshness::Live,
            provenance_refs: urn.map(str::to_owned).into_iter().collect(),
            missing_reason: value.is_none().then(|| MISSING_STATUS_REASON.to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Precision, TruthField, TruthState};

    #[test]
    fn truth_status_is_known_only_for_a_non_blank_status() {
        let known = TruthField::status(Some("ACTIVE"), Some("milestone-ref"), 3);
        assert_eq!(known.state, TruthState::Known);
        assert_eq!(known.value.as_deref(), Some("ACTIVE"));
        assert_eq!(known.missing_reason, None);
        assert_eq!(known.provenance_refs, ["milestone-ref"]);
        for missing in [None, Some(""), Some("  ")] {
            let unknown = TruthField::status(missing, None, 1);
            assert_eq!(unknown.state, TruthState::Unknown);
            assert_eq!(unknown.value, None);
            assert_eq!(unknown.precision, Precision::Unavailable);
            assert!(unknown.missing_reason.is_some());
        }
    }
}
