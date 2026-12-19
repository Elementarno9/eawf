//! The seal file `.ea/state/MLS-NNNN.json`: the one committed record of a
//! Milestone, holding keys, outcomes and approvals only. No field holds a
//! digest, and no string value may hide one: a committed digest has no
//! verifier on a clone, which has no local log to check it against.

use std::fmt;
use std::io;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{DomainError, ErrorCode};
use crate::keys::{
    BatchKey, CriterionKey, KeyError, MilestoneKey, OperatorKey, PlanRevisionKey, QuestionKey,
    SettingLeaf, TaskKey, TrackKey,
};

/// The subject a seal refusal names before its cause.
const SEAL: &str = "seal";

/// The shortest run of hex characters refused as a digest: the length of
/// a git object id, the shortest committed digest a legacy tree held.
const HEX_RUN: usize = 40;

/// A string that does not match the form of the value it was parsed as.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not {what}")]
pub struct FormError {
    /// The form expected, such as `an RFC 3339 UTC time`.
    pub what: &'static str,
    /// The refused string.
    pub value: String,
}

/// Declares one newtype over `String`, accepted only when `$valid` holds.
macro_rules! text_type {
    ($(#[$doc:meta])* $name:ident, $what:literal, $valid:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Returns the value as written.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = FormError;

            /// Accepts `value` when it has this type's form.
            ///
            /// # Errors
            ///
            /// Returns a [`FormError`] naming the expected form otherwise.
            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid: fn(&str) -> bool = $valid;
                if valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(FormError { what: $what, value })
                }
            }
        }

        impl FromStr for $name {
            type Err = FormError;

            /// Parses `value` as this type.
            ///
            /// # Errors
            ///
            /// Returns a [`FormError`] when `value` does not have its form.
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_type!(
    /// A committed time, RFC 3339 in UTC to the second:
    /// `2027-01-14T09:12:40Z`.
    UtcTimestamp,
    "an RFC 3339 UTC time such as 2027-01-14T09:12:40Z",
    is_utc_timestamp
);
text_type!(
    /// A release version, `MAJOR.MINOR.PATCH` with an optional
    /// `-<pre-release>`, such as `0.3.0` or `0.1.0-dev.1`.
    Version,
    "a version such as 0.3.0 or 0.1.0-dev.1",
    is_version
);

fn is_utc_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    let number = |range: std::ops::Range<usize>, low: u32, high: u32| {
        s[range]
            .parse::<u32>()
            .is_ok_and(|n| (low..=high).contains(&n))
    };
    // ASCII first, so the slices below fall on character boundaries.
    s.is_ascii()
        && b.len() == 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && [0..4, 5..7, 8..10, 11..13, 14..16, 17..19]
            .into_iter()
            .all(|range| b[range].iter().all(u8::is_ascii_digit))
        && number(5..7, 1, 12)
        && number(8..10, 1, 31)
        && number(11..13, 0, 23)
        && number(14..16, 0, 59)
        && number(17..19, 0, 60)
}

fn is_version(s: &str) -> bool {
    let (core, pre) = match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (s, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| is_version_number(part))
        && pre.is_none_or(|pre| {
            pre.split('.').all(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        })
}

/// `0` or a number without leading zeros, so each version has one
/// spelling.
fn is_version_number(s: &str) -> bool {
    s == "0" || (!s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()))
}

/// The final status of a Task at the seal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SealTaskStatus {
    /// Delivered.
    Completed,
    /// Left out of the delivery by its plan.
    Dropped,
    /// Stopped before delivery.
    Cancelled,
}

/// The outcome of one declared criterion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The criterion holds and its evidence is recorded.
    Met,
    /// The criterion was attempted and does not hold.
    Unmet,
    /// Nobody attempted the criterion.
    NotAttempted,
}

/// The applied PlanRevision of the sealed Milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealPlan {
    /// The applied PlanRevision; its body is a local blob.
    pub revision: PlanRevisionKey,
    /// When its approval sealed.
    pub approved_at: UtcTimestamp,
}

/// One Task the plan declared, delivered or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SealTask {
    /// The Task's key.
    pub key: TaskKey,
    /// Its final status at the seal.
    pub status: SealTaskStatus,
    /// One `[id, outcome]` pair per declared criterion.
    pub criteria: Vec<(CriterionKey, Outcome)>,
}

/// A later correction of a criterion outcome an earlier seal recorded;
/// the earlier seal is never edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Correction {
    /// The Milestone whose seal holds the corrected row.
    pub milestone: MilestoneKey,
    /// The Task of the corrected row.
    pub task: TaskKey,
    /// The corrected criterion.
    pub criterion: CriterionKey,
    /// The outcome now in force.
    pub outcome: Outcome,
}

/// The highest number allocated per key kind at seal time, so a clone
/// never reuses the key of a draft or cancelled entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct High {
    /// Milestone keys.
    pub milestone: u32,
    /// Batch keys.
    pub batch: u32,
    /// Task keys.
    pub task: u32,
    /// PlanRevision keys.
    pub plan: u32,
    /// Decision keys.
    pub decision: u32,
    /// Question keys.
    pub question: u32,
}

/// The eawf release whose tree an imported seal came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum ImportedFrom {
    /// eawf 0.7.4, the only release the importer reads.
    #[serde(rename = "0.7.4")]
    Eawf074,
}

/// The block an imported seal adds: the facts git cannot rebuild for a
/// legacy Milestone, because the new repository starts from one root
/// commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ImportedWire", into = "ImportedWire")]
pub struct Imported {
    /// The release whose tree was imported.
    pub from: ImportedFrom,
    /// The released version that shipped the Milestone; `None` when no
    /// legacy release record names it.
    pub version: Option<Version>,
    /// Legacy Batch membership, in Batch key order.
    pub batches: Vec<(BatchKey, Vec<TaskKey>)>,
}

/// The wire form of [`Imported`]. The map is ordered by its string keys,
/// which is Batch key order because Batch keys have a fixed width.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImportedWire {
    from: ImportedFrom,
    version: Option<Version>,
    batches: std::collections::BTreeMap<String, Vec<TaskKey>>,
}

impl TryFrom<ImportedWire> for Imported {
    type Error = KeyError;

    fn try_from(wire: ImportedWire) -> Result<Self, Self::Error> {
        let batches = wire
            .batches
            .into_iter()
            .map(|(batch, tasks)| BatchKey::try_from(batch).map(|batch| (batch, tasks)))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            from: wire.from,
            version: wire.version,
            batches,
        })
    }
}

impl From<Imported> for ImportedWire {
    fn from(imported: Imported) -> Self {
        Self {
            from: imported.from,
            version: imported.version,
            batches: imported
                .batches
                .into_iter()
                .map(|(batch, tasks)| (batch.into(), tasks))
                .collect(),
        }
    }
}

/// The closed set of answers an approval row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    /// Approval of a PlanRevision.
    Plan,
    /// Approval of an envelope amendment, a child PlanRevision.
    Envelope,
    /// The answer to a fork question.
    Fork,
    /// Approval to open the Milestone's pull request.
    ShipOpen,
    /// Acceptance of a Milestone.
    Accept,
    /// Acceptance of a Milestone with a criterion left unmet, in place of
    /// `accept`.
    UnmetCriterion,
    /// Approval of a Milestone's pre-release.
    Prerelease,
    /// Approval of a release version.
    Release,
}

impl ApprovalKind {
    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Envelope => "envelope",
            Self::Fork => "fork",
            Self::ShipOpen => "ship_open",
            Self::Accept => "accept",
            Self::UnmetCriterion => "unmet_criterion",
            Self::Prerelease => "prerelease",
            Self::Release => "release",
        }
    }
}

/// The subject an approval row answers about; its form follows the kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ApprovalRef {
    /// The PlanRevision of a `plan` or `envelope` row.
    PlanRevision(PlanRevisionKey),
    /// The question of a `fork` row.
    Question(QuestionKey),
    /// The Milestone of a `ship_open`, `accept`, `unmet_criterion` or
    /// `prerelease` row.
    Milestone(MilestoneKey),
    /// The version of a `release` row.
    Version(Version),
}

impl ApprovalRef {
    /// Parses `value` in the form `kind` takes.
    fn parse(kind: ApprovalKind, value: &str) -> Option<Self> {
        match kind {
            ApprovalKind::Plan | ApprovalKind::Envelope => {
                value.parse().ok().map(Self::PlanRevision)
            }
            ApprovalKind::Fork => value.parse().ok().map(Self::Question),
            ApprovalKind::ShipOpen
            | ApprovalKind::Accept
            | ApprovalKind::UnmetCriterion
            | ApprovalKind::Prerelease => value.parse().ok().map(Self::Milestone),
            ApprovalKind::Release => value.parse().ok().map(Self::Version),
        }
    }

    /// Returns the form a `ref` of `kind` takes, for a refusal.
    const fn expected(kind: ApprovalKind) -> &'static str {
        match kind {
            ApprovalKind::Plan | ApprovalKind::Envelope => "a PlanRevision key PRV-<NNNN>",
            ApprovalKind::Fork => "a question key ACT-<NNNN>",
            ApprovalKind::ShipOpen
            | ApprovalKind::Accept
            | ApprovalKind::UnmetCriterion
            | ApprovalKind::Prerelease => "a Milestone key MLS-<NNNN>",
            ApprovalKind::Release => "a version",
        }
    }
}

impl fmt::Display for ApprovalRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PlanRevision(key) => key.fmt(f),
            Self::Question(key) => key.fmt(f),
            Self::Milestone(key) => key.fmt(f),
            Self::Version(version) => version.fmt(f),
        }
    }
}

/// The option id an answer chose: one, or several for a multi-select
/// fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ApprovalChoice {
    /// One option id.
    One(String),
    /// The option ids of a multi-select fork.
    Many(Vec<String>),
}

/// A configuration answer, `<leaf>=<value>`, inside a `by` value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SettingAnswer {
    /// The configuration leaf that answered.
    pub leaf: SettingLeaf,
    /// Its value, never empty.
    pub value: String,
}

impl SettingAnswer {
    fn parse(text: &str) -> Option<Self> {
        let (leaf, value) = text.split_once('=')?;
        let leaf = leaf.parse().ok()?;
        (!value.is_empty()).then(|| Self {
            leaf,
            value: value.to_owned(),
        })
    }
}

impl fmt::Display for SettingAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.leaf, self.value)
    }
}

/// Who answered an approval: an operator, a setting, a window default or
/// the hosting service's merge. The merging account is never recorded.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub enum ApprovalBy {
    /// `operator:<principal>`.
    Operator(OperatorKey),
    /// `setting:<leaf>=<value>`.
    Setting(SettingAnswer),
    /// `window:<leaf>=<value>`.
    Window(SettingAnswer),
    /// `host:merge`, the hosting service performed the merge.
    HostMerge,
}

/// A `by` value outside the forms its row admits.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not a by form: expected {expected}")]
pub struct ByError {
    /// The forms the row admits.
    pub expected: &'static str,
    /// The refused value.
    pub value: String,
}

impl ApprovalBy {
    /// Parses one of the four forms.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text == "host:merge" {
            return Some(Self::HostMerge);
        }
        let (form, rest) = text.split_once(':')?;
        match form {
            "operator" => rest.parse().ok().map(Self::Operator),
            "setting" => SettingAnswer::parse(rest).map(Self::Setting),
            "window" => SettingAnswer::parse(rest).map(Self::Window),
            _ => None,
        }
    }
}

impl TryFrom<String> for ApprovalBy {
    type Error = ByError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or(ByError {
            expected: "operator:<principal>, setting:<leaf>=<value>, window:<leaf>=<value> or host:merge",
            value,
        })
    }
}

impl From<ApprovalBy> for String {
    fn from(by: ApprovalBy) -> Self {
        by.to_string()
    }
}

impl fmt::Display for ApprovalBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operator(principal) => write!(f, "operator:{principal}"),
            Self::Setting(answer) => write!(f, "setting:{answer}"),
            Self::Window(answer) => write!(f, "window:{answer}"),
            Self::HostMerge => f.write_str("host:merge"),
        }
    }
}

/// One sealed answer. Its `ref` takes the form its kind names, and only a
/// `fork` row carries an array choice or `added`, so a parsed row that
/// breaks either rule is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ApprovalRowWire", into = "ApprovalRowWire")]
pub struct ApprovalRow {
    /// What was answered.
    pub kind: ApprovalKind,
    /// The subject of the answer, the wire's `ref`.
    pub subject: ApprovalRef,
    /// The option id or ids chosen.
    pub choice: ApprovalChoice,
    /// Labels of operator-added options that were chosen; `fork` only.
    pub added: Option<Vec<String>>,
    /// When the answer sealed.
    pub at: UtcTimestamp,
    /// Who answered.
    pub by: ApprovalBy,
}

/// The wire form of [`ApprovalRow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApprovalRowWire {
    kind: ApprovalKind,
    #[serde(rename = "ref")]
    subject: String,
    choice: ApprovalChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    added: Option<Vec<String>>,
    at: UtcTimestamp,
    by: ApprovalBy,
}

/// An approval row whose fields disagree with its kind.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalRowError {
    /// The `ref` does not take the form the kind names.
    #[error("a {} row's ref {value:?} is not {}", kind.as_str(), ApprovalRef::expected(*kind))]
    Ref {
        /// The row's kind.
        kind: ApprovalKind,
        /// The refused `ref`.
        value: String,
    },
    /// An array choice on a row other than `fork`.
    #[error("a {} row's choice is an array; only a fork row chooses several options", kind.as_str())]
    ChoiceArray {
        /// The row's kind.
        kind: ApprovalKind,
    },
    /// `added` on a row other than `fork`.
    #[error("a {} row carries added; only a fork row does", kind.as_str())]
    Added {
        /// The row's kind.
        kind: ApprovalKind,
    },
}

impl TryFrom<ApprovalRowWire> for ApprovalRow {
    type Error = ApprovalRowError;

    fn try_from(wire: ApprovalRowWire) -> Result<Self, Self::Error> {
        let kind = wire.kind;
        let subject = ApprovalRef::parse(kind, &wire.subject).ok_or(ApprovalRowError::Ref {
            kind,
            value: wire.subject,
        })?;
        if kind != ApprovalKind::Fork {
            if matches!(wire.choice, ApprovalChoice::Many(_)) {
                return Err(ApprovalRowError::ChoiceArray { kind });
            }
            if wire.added.is_some() {
                return Err(ApprovalRowError::Added { kind });
            }
        }
        Ok(Self {
            kind,
            subject,
            choice: wire.choice,
            added: wire.added,
            at: wire.at,
            by: wire.by,
        })
    }
}

impl From<ApprovalRow> for ApprovalRowWire {
    fn from(row: ApprovalRow) -> Self {
        Self {
            kind: row.kind,
            subject: row.subject.to_string(),
            choice: row.choice,
            added: row.added,
            at: row.at,
            by: row.by,
        }
    }
}

/// The seal of one Milestone, written once when its pull request opens
/// and never edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Seal {
    /// The store format of this file.
    pub format: u32,
    /// The sealed Milestone; equals the file name.
    pub milestone: MilestoneKey,
    /// The Track the Milestone serves.
    pub track: TrackKey,
    /// The applied PlanRevision.
    pub plan: SealPlan,
    /// Every Task the plan declared, delivered or not.
    pub tasks: Vec<SealTask>,
    /// Every answer sealed since the previous seal on this branch, in
    /// `at` order.
    pub approvals: Vec<ApprovalRow>,
    /// Corrections of earlier seals' rows.
    pub corrections: Vec<Correction>,
    /// Sealed Milestones whose pull request was closed unmerged.
    pub abandoned: Vec<MilestoneKey>,
    /// The key counters at seal time.
    pub high: High,
    /// Present only on a seal the 0.7.4 importer wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<Imported>,
}

impl Seal {
    /// Parses a seal file.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal when `text` breaks the
    /// closed model, such as an unknown or digest-named key, or when a
    /// string value holds a digest.
    pub fn parse(text: &str) -> Result<Self, DomainError> {
        let seal: Self = serde_json::from_str(text).map_err(|e| schema_refusal(SEAL, e))?;
        seal.validate()?;
        Ok(seal)
    }

    /// Renders the seal in its pretty form: one top-level key per line and
    /// one Task, approval or correction per line, so a diff shows one line
    /// per Task. The text ends with a newline.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal when the seal breaks
    /// a rule its fields cannot express, such as an array choice on a row
    /// other than `fork`, or when a string value holds a digest.
    pub fn to_pretty(&self) -> Result<String, DomainError> {
        self.validate()?;
        self.render().map_err(|e| schema_refusal(SEAL, e))
    }

    /// Applies the rules a typed value can still break: reading its JSON
    /// back runs the closed-model checks, and no string may hold a digest.
    fn validate(&self) -> Result<(), DomainError> {
        let value = serde_json::to_value(self).map_err(|e| schema_refusal(SEAL, e))?;
        refuse_digests(SEAL, &value)?;
        serde_json::from_value::<Self>(value).map_err(|e| schema_refusal(SEAL, e))?;
        Ok(())
    }

    fn render(&self) -> Result<String, serde_json::Error> {
        let mut fields = vec![
            inline_field("format", &self.format)?,
            inline_field("milestone", &self.milestone)?,
            inline_field("track", &self.track)?,
            inline_field("plan", &self.plan)?,
            row_per_line_field("tasks", &self.tasks)?,
            row_per_line_field("approvals", &self.approvals)?,
            row_per_line_field("corrections", &self.corrections)?,
            inline_field("abandoned", &self.abandoned)?,
            inline_field("high", &self.high)?,
        ];
        if let Some(imported) = &self.imported {
            fields.push(inline_field("imported", imported)?);
        }
        Ok(format!("{{\n{}\n}}\n", fields.join(",\n")))
    }
}

fn inline_field<T: Serialize>(name: &str, value: &T) -> Result<String, serde_json::Error> {
    Ok(format!(" \"{name}\": {}", to_spaced_json(value)?))
}

fn row_per_line_field<T: Serialize>(name: &str, rows: &[T]) -> Result<String, serde_json::Error> {
    if rows.is_empty() {
        return Ok(format!(" \"{name}\": []"));
    }
    let rows = rows
        .iter()
        .map(|row| to_spaced_json(row).map(|row| format!("  {row}")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!(" \"{name}\": [\n{}\n ]", rows.join(",\n")))
}

/// Writes JSON on one line with a space after each `,` and `:`, the form
/// of a seal row and a Decision line.
struct Spaced;

impl serde_json::ser::Formatter for Spaced {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

/// Serialises `value` on one line in the spaced form.
pub(crate) fn to_spaced_json<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut out = Vec::new();
    value.serialize(&mut serde_json::Serializer::with_formatter(
        &mut out, Spaced,
    ))?;
    String::from_utf8(out).map_err(serde::ser::Error::custom)
}

/// Returns whether `text` holds a digest: a `sha256:` prefix or a run of
/// [`HEX_RUN`] hex characters.
fn holds_digest(text: &str) -> bool {
    let mut run = 0;
    text.contains("sha256:")
        || text.bytes().any(|b| {
            run = if b.is_ascii_hexdigit() { run + 1 } else { 0 };
            run >= HEX_RUN
        })
}

/// Refuses a committed record any string value of which holds a digest.
pub(crate) fn refuse_digests(subject: &str, value: &Value) -> Result<(), DomainError> {
    match value {
        Value::String(text) if holds_digest(text) => Err(schema_refusal(
            subject,
            format!("{text:?} holds a digest, which committed state never carries"),
        )),
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| refuse_digests(subject, item)),
        Value::Object(map) => map
            .values()
            .try_for_each(|item| refuse_digests(subject, item)),
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}

/// Builds the `schema_validation_failed` refusal of a committed record.
pub(crate) fn schema_refusal(subject: &str, cause: impl fmt::Display) -> DomainError {
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message: format!("{subject}: {cause}"),
        entity_ref: None,
        guard: None,
        remediation: "rewrite the record in the closed shape of its file".to_owned(),
    }
}
