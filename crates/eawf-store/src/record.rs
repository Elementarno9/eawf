//! The log record envelope, the closed set of record kinds with one typed
//! payload each, and the record id.
//!
//! A line is read in two steps: the envelope with `data` kept as JSON, then
//! `data` with the closed type its `kind` selects. Both steps run through
//! `Fields`, which keeps the path of the field a refusal is about, so an
//! error names `data.path` rather than only the cause.

use std::fmt;
use std::marker::PhantomData;

use eawf_layout::Instance;
use eawf_model::domain::AppendKind;
use eawf_model::keys::{
    BatchKey, CriterionKey, Digest, MilestoneKey, ProjectCode, RunKey, TaskKey, TrackKey,
};
use eawf_model::plan::{EvidenceKind, PlanRevisionProposal};
use eawf_model::rows::{BatchRow, BlobRef, MilestoneRow, StoredMilestoneStatus, TaskRow, TrackRow};
use eawf_model::run::RunRecord;
use eawf_model::seal::{FormError, Version};
use eawf_model::status::{BatchStatus, PlanRevisionStatus, RunStatus, TaskStatus, TrackStatus};
use eawf_model::urn::Urn;
use schemars::JsonSchema;
use serde::de::{self, DeserializeOwned, DeserializeSeed, IntoDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::error::StoreError;
use crate::relpath::RelPath;

/// A write time, RFC 3339 in UTC to the millisecond:
/// `2027-01-14T09:12:40.118Z`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct UtcMillis(String);

impl UtcMillis {
    /// Returns the time as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UtcMillis {
    type Error = FormError;

    /// Accepts `value` when it is `YYYY-MM-DDTHH:MM:SS.mmmZ`.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] naming the expected form otherwise.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_utc_millis(&value) {
            Ok(Self(value))
        } else {
            Err(FormError {
                what: "an RFC 3339 UTC time with milliseconds such as 2027-01-14T09:12:40.118Z",
                value,
            })
        }
    }
}

impl From<UtcMillis> for String {
    fn from(at: UtcMillis) -> Self {
        at.0
    }
}

fn is_utc_millis(s: &str) -> bool {
    let b = s.as_bytes();
    let number = |range: std::ops::Range<usize>, low: u32, high: u32| {
        s[range]
            .parse::<u32>()
            .is_ok_and(|n| (low..=high).contains(&n))
    };
    // ASCII first, so the slices below fall on character boundaries.
    s.is_ascii()
        && b.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && [0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..23]
            .into_iter()
            .all(|range| b[range].iter().all(u8::is_ascii_digit))
        && number(5..7, 1, 12)
        && number(8..10, 1, 31)
        && number(11..13, 0, 23)
        && number(14..16, 0, 59)
        && number(17..19, 0, 60)
}

/// The two log streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StreamName {
    /// Entity mutations, `state.jsonl`.
    State,
    /// Run facts, one `run-YYYY-MM.jsonl` per UTC month.
    Run,
}

/// The binary and instance that opened a segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriterInfo {
    /// The eawf version.
    pub version: Version,
    /// The instance name, such as `default` or `dev`.
    #[serde(serialize_with = "write_instance", deserialize_with = "read_instance")]
    #[schemars(with = "String")]
    pub instance: Instance,
}

fn write_instance<S: Serializer>(instance: &Instance, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(instance.as_str())
}

fn read_instance<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Instance, D::Error> {
    let name = String::deserialize(deserializer)?;
    Instance::parse(&name).map_err(de::Error::custom)
}

/// `segment.open`: the first line of every segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SegmentOpen {
    /// The stream the segment belongs to.
    pub stream: StreamName,
    /// The segment's name: `1`, `2` and so on in `state`, `YYYY-MM` in
    /// `run`.
    pub segment: String,
    /// The digest of the last line of the previous segment; present and
    /// null on a stream's first segment.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub prev_segment_head: Option<Digest>,
    /// The store format the segment is written in.
    pub format: u32,
    /// The binary that opened the segment.
    pub writer: WriterInfo,
}

/// `milestone.sealed`: ties the log to a committed seal file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneSealed {
    /// The sealed Milestone.
    pub milestone: MilestoneKey,
    /// The digest of the seal file's bytes.
    pub seal_sha256: Digest,
    /// The `seq` of the last record the seal reflects.
    pub log_seq: u64,
}

/// `criterion.evidence`: a Task criterion cites an evidence file by path
/// and digest. Its path refuses a NUL, which the committed row type does
/// not, because a log line can carry one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriterionEvidence {
    /// The Task whose criterion cites the file.
    pub task: TaskKey,
    /// The citing criterion.
    pub criterion: CriterionKey,
    /// The evidence file.
    #[schemars(with = "eawf_model::rows::RepoPath")]
    pub path: RelPath,
    /// The digest of the evidence file.
    pub sha256: Digest,
}

/// `task.status`: a Task moved to a status; a `state` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskStatusSet {
    /// The Task.
    pub task: TaskKey,
    /// Its new status.
    pub status: TaskStatus,
    /// The request a transition sent; absent on a record no client
    /// request wrote, such as an imported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestStamp>,
}

/// `run.status`: a Run moved to a status; a `run` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStatusSet {
    /// The Run.
    pub run: RunKey,
    /// Its new status.
    pub status: RunStatus,
    /// The request a transition sent; absent on a record no client
    /// request wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestStamp>,
}

/// The key kinds the importer renumbers, named by an `import.alias` record.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum AliasKind {
    /// `MLS-<NNNN>`.
    Milestone,
    /// `BAT-<NNNN>`.
    Batch,
    /// `<PROJECT>-<NNNN>`.
    Task,
    /// `PRV-<NNNN>`.
    Plan,
    /// `D<N>`.
    Decision,
}

impl AliasKind {
    /// Returns the name the wire carries, such as `milestone`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Milestone => "milestone",
            Self::Batch => "batch",
            Self::Task => "task",
            Self::Plan => "plan",
            Self::Decision => "decision",
        }
    }
}

impl fmt::Display for AliasKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `import.alias`: a legacy key the importer moved to a new key; the only
/// link between the two, as commit trailers keep the old one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportAlias {
    /// The kind of both keys.
    pub kind: AliasKind,
    /// The key in the legacy tree.
    pub old_key: String,
    /// The key every converted record uses instead.
    pub new_key: String,
}

/// `legacy.entity`: the text of a legacy Milestone, Batch, Task,
/// PlanRevision, Track, open question or pending action, which no seal
/// holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyEntity {
    /// The legacy collection, such as `task` or `pending_action`.
    pub collection: String,
    /// The entity's key, after any alias.
    pub key: String,
    /// The legacy fields as imported and scrubbed; legacy content, so its
    /// shape stays open.
    #[schemars(with = "Map<String, Value>")]
    pub row: Value,
}

/// `legacy.decision`: a legacy Decision in full, the rationale included;
/// the only record of an OBSOLETE or PROPOSED one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyDecisionRecord {
    /// The Decision's key, after any alias.
    pub key: String,
    /// Its effective status in the legacy tree, such as `OBSOLETE`.
    pub status: String,
    /// The legacy fields as imported and scrubbed.
    #[schemars(with = "Map<String, Value>")]
    pub row: Value,
}

/// `legacy.ref`: a commit id or digest a legacy row held, kept local and
/// never resolved against the new history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyRef {
    /// The legacy collection of the row.
    pub collection: String,
    /// The row's key, after any alias.
    pub key: String,
    /// The dotted path of the field that held it.
    pub field: String,
    /// The commit id or digest as the row held it.
    pub old: String,
    /// The commit the rewrite map leads it to; `None` when the map does
    /// not hold it.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub new: Option<String>,
}

/// `memory.note`: a legacy memory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryNoteRecord {
    /// The entry's id.
    pub key: String,
    /// The legacy fields as imported and scrubbed.
    #[schemars(with = "Map<String, Value>")]
    pub row: Value,
}

/// The request a mutation record answers: the operation, the client's
/// idempotency key and the digest of the request's parameters, so a retry
/// of the request is told apart from a reuse of its key for another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestStamp {
    /// The hub operation, such as `domain.transition.apply`.
    pub operation: String,
    /// The client's name for the request.
    pub idempotency_key: String,
    /// The SHA-256 of the canonical JSON of the request's parameters.
    pub digest: Digest,
}

impl RequestStamp {
    /// Stamps `request`, the parameters of `operation`, under
    /// `idempotency_key`; the digest covers the canonical JSON of
    /// `request` (keys sorted, separators `,` and `:`), so two spellings
    /// of one request get one digest.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Encode`] when the digest does not form, which
    /// a SHA-256 written as hex never causes.
    pub fn new(
        operation: &str,
        idempotency_key: &str,
        request: &Value,
    ) -> Result<Self, StoreError> {
        let mut text = String::new();
        write_canonical(request, &mut text);
        let hex: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let digest =
            Digest::try_from(format!("sha256:{hex}")).map_err(|error| StoreError::Encode {
                kind: "request",
                reason: error.to_string(),
            })?;
        Ok(Self {
            operation: operation.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            digest,
        })
    }
}

/// The row of an entity a create admitted, tagged by its kind:
/// `{"kind": "task", "row": {...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "row",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum EntityRow {
    /// A Track.
    Track(TrackRow),
    /// A Milestone.
    Milestone(MilestoneRow),
    /// A Batch.
    Batch(BatchRow),
    /// A Task.
    Task(TaskRow),
    /// A Run.
    Run(RunRecord),
}

/// `entity.created`: a create admitted one entity in its first status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityCreated {
    /// The request the record answers.
    pub request: RequestStamp,
    /// The admitted row.
    pub entity: EntityRow,
}

/// The fields of a Milestone an edit sets; an absent one stays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneEdit {
    /// The Milestone.
    pub key: MilestoneKey,
    /// Its new title.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub title: Option<String>,
    /// Its new long-form purpose.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub description: Option<String>,
}

/// The fields of a Track an edit sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackEdit {
    /// The Track.
    pub key: TrackKey,
    /// Its new name.
    pub name: String,
}

/// An edit, tagged by the kind of the entity it changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "set",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum EntityEdit {
    /// A Milestone's title or description.
    Milestone(MilestoneEdit),
    /// A Track's name.
    Track(TrackEdit),
}

/// `entity.edited`: an edit changed fields of one entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityEdited {
    /// The request the record answers.
    pub request: RequestStamp,
    /// The change.
    pub edit: EntityEdit,
}

/// One move of an entity from its status to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Moved<K, S> {
    /// The entity.
    pub key: K,
    /// Its status before.
    pub from: S,
    /// Its status after.
    pub to: S,
}

/// A move, tagged by the kind of the entity it moves. A Milestone moves
/// only between stored statuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "move",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum StatusMove {
    /// A Track.
    Track(Moved<TrackKey, TrackStatus>),
    /// A Milestone.
    Milestone(Moved<MilestoneKey, StoredMilestoneStatus>),
    /// A Batch.
    Batch(Moved<BatchKey, BatchStatus>),
}

/// `entity.status`: a transition moved a Track, Milestone or Batch, the
/// kinds without a status record of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntityStatusSet {
    /// The request the record answers.
    pub request: RequestStamp,
    /// The move.
    pub entity: StatusMove,
}

/// `plan.submitted`: a PlanRevision filed with the status its plan check
/// gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanSubmitted {
    /// The request the record answers.
    pub request: RequestStamp,
    /// The revision's status.
    pub status: PlanRevisionStatus,
    /// The proposal as submitted; it names the revision's key and its
    /// Milestone.
    pub proposal: Box<PlanRevisionProposal>,
}

/// `record.appended`: an audit, Decision or artifact record filed by a
/// client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordAppended {
    /// The request the record answers.
    pub request: RequestStamp,
    /// Which record it is.
    pub kind: AppendKind,
    /// The record as the client sent it; client content, so its shape
    /// stays open.
    #[schemars(with = "Map<String, Value>")]
    pub record: Value,
}

/// `evidence.recorded`: an evidence row filed about an entity under the
/// next free `EVD-<NNNN>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRecorded {
    /// The request the record answers.
    pub request: RequestStamp,
    /// The entity the evidence is about.
    pub subject: Urn,
    /// What kind of record the evidence is.
    pub kind: EvidenceKind,
    /// What it shows.
    pub summary: String,
}

/// Declares [`Kind`] and [`Body`] from one row per kind, so a kind's wire
/// name, stream and payload type cannot drift apart.
macro_rules! kinds {
    ($($(#[$doc:meta])* $variant:ident($ty:ty) = $wire:literal, $stream:expr;)*) => {
        /// The closed set of record kinds.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum Kind {
            $(
                $(#[$doc])*
                #[serde(rename = $wire)]
                $variant,
            )*
        }

        impl Kind {
            /// Returns the wire name, such as `segment.open`.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                }
            }

            /// Returns the stream a record of this kind is written to, or
            /// `None` for `segment.open`, which opens a segment of either.
            #[must_use]
            pub const fn stream(self) -> Option<StreamName> {
                match self {
                    $(Self::$variant => $stream,)*
                }
            }
        }

        /// A typed record payload, one variant per kind.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum Body {
            $(
                $(#[$doc])*
                $variant($ty),
            )*
        }

        impl Body {
            /// Returns the kind of this payload.
            #[must_use]
            pub const fn kind(&self) -> Kind {
                match self {
                    $(Self::$variant(_) => Kind::$variant,)*
                }
            }

            fn parse(kind: Kind, data: Map<String, Value>) -> Result<Self, FieldError> {
                match kind {
                    $(Kind::$variant => <$ty>::deserialize(Fields::new(data)).map(Self::$variant),)*
                }
            }
        }

        impl Serialize for Body {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(Self::$variant(body) => body.serialize(serializer),)*
                }
            }
        }
    };
}

kinds! {
    /// `segment.open`.
    SegmentOpen(SegmentOpen) = "segment.open", None;
    /// `milestone.sealed`.
    MilestoneSealed(MilestoneSealed) = "milestone.sealed", Some(StreamName::State);
    /// `criterion.evidence`.
    CriterionEvidence(CriterionEvidence) = "criterion.evidence", Some(StreamName::State);
    /// `task.status`.
    TaskStatus(TaskStatusSet) = "task.status", Some(StreamName::State);
    /// `run.status`.
    RunStatus(RunStatusSet) = "run.status", Some(StreamName::Run);
    /// `import.alias`.
    ImportAlias(ImportAlias) = "import.alias", Some(StreamName::State);
    /// `legacy.entity`.
    LegacyEntity(LegacyEntity) = "legacy.entity", Some(StreamName::State);
    /// `legacy.decision`.
    LegacyDecision(LegacyDecisionRecord) = "legacy.decision", Some(StreamName::State);
    /// `legacy.ref`.
    LegacyRef(LegacyRef) = "legacy.ref", Some(StreamName::State);
    /// `memory.note`.
    MemoryNote(MemoryNoteRecord) = "memory.note", Some(StreamName::State);
    /// `entity.created`.
    EntityCreated(EntityCreated) = "entity.created", Some(StreamName::State);
    /// `entity.edited`.
    EntityEdited(EntityEdited) = "entity.edited", Some(StreamName::State);
    /// `entity.status`.
    EntityStatus(EntityStatusSet) = "entity.status", Some(StreamName::State);
    /// `plan.submitted`.
    PlanSubmitted(PlanSubmitted) = "plan.submitted", Some(StreamName::State);
    /// `record.appended`.
    RecordAppended(RecordAppended) = "record.appended", Some(StreamName::State);
    /// `evidence.recorded`.
    EvidenceRecorded(EvidenceRecorded) = "evidence.recorded", Some(StreamName::State);
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A record's payload: inline, or the reference to a blob holding a
/// `state` body over the record cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// The typed payload.
    Inline(Body),
    /// The body is in the blob store; the envelope keeps its kind.
    Blob {
        /// The record's kind.
        kind: Kind,
        /// The blob holding the body.
        blob: BlobRef,
    },
}

impl Payload {
    /// Returns the record's kind.
    #[must_use]
    pub const fn kind(&self) -> Kind {
        match self {
            Self::Inline(body) => body.kind(),
            Self::Blob { kind, .. } => *kind,
        }
    }

    fn parse(kind: Kind, data: Value) -> Result<Self, FieldError> {
        let Value::Object(data) = data else {
            return Err(de::Error::custom("is not a JSON object"));
        };
        // `{blob, bytes}` is the only shape no kind's payload has, so it
        // marks a body moved to the blob store.
        let is_blob = data.len() == 2 && data.contains_key("blob") && data.contains_key("bytes");
        if !is_blob {
            return Body::parse(kind, data).map(Self::Inline);
        }
        if kind.stream() != Some(StreamName::State) {
            return Err(de::Error::custom(format!(
                "a {kind} record cannot cite a blob; only state records do"
            )));
        }
        let blob = BlobRef::deserialize(Fields::new(data))?;
        Ok(Self::Blob { kind, blob })
    }
}

impl Serialize for Payload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Inline(body) => body.serialize(serializer),
            Self::Blob { blob, .. } => blob.serialize(serializer),
        }
    }
}

/// One log line, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The counter of the line in its stream, from 0, without gaps.
    pub seq: u64,
    /// The digest of the previous line; `None` only on a stream's first
    /// line.
    pub prev: Option<Digest>,
    /// The write time.
    pub at: UtcMillis,
    /// `hub`, a principal or a host harness id.
    pub actor: String,
    /// The repository's project code.
    pub repo: ProjectCode,
    /// The typed payload.
    pub payload: Payload,
}

/// The wire form of a line, in envelope field order. Read with `data` as
/// JSON and written with `data` as the typed payload.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Envelope<D> {
    seq: u64,
    // Present and null on a stream's first line; never absent.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    prev: Option<Digest>,
    at: UtcMillis,
    kind: Kind,
    actor: String,
    repo: ProjectCode,
    data: D,
}

/// The fields the record id covers: the envelope without `seq` and
/// `prev`, which differ between machines for the same record.
#[derive(Serialize)]
struct IdView<'a> {
    at: &'a UtcMillis,
    kind: Kind,
    actor: &'a str,
    repo: &'a ProjectCode,
    data: &'a Payload,
}

impl Record {
    /// Parses one log line, without its newline, in the closed envelope
    /// and the closed payload of its kind.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Record`] when the line is not JSON, misses an
    /// envelope field or carries another, has a `prev`, `at`, `repo` or
    /// `kind` outside its form, or a `data` outside the payload of its
    /// kind; the error names the line's `seq` when it has a readable one,
    /// and the dotted path of the refused field.
    pub fn parse_line(line: &str) -> Result<Self, StoreError> {
        let value: Value = serde_json::from_str(line).map_err(|e| StoreError::Record {
            seq: None,
            field: None,
            reason: e.to_string(),
        })?;
        let seq = value.get("seq").and_then(Value::as_u64);
        let envelope: Envelope<Value> = typed(value).map_err(|e| e.into_store(seq, &[]))?;
        let payload = Payload::parse(envelope.kind, envelope.data)
            .map_err(|e| e.into_store(seq, &["data"]))?;
        Ok(Self {
            seq: envelope.seq,
            prev: envelope.prev,
            at: envelope.at,
            actor: envelope.actor,
            repo: envelope.repo,
            payload,
        })
    }

    /// Writes the record as one line, without the newline, with the
    /// envelope fields in their spec order and each payload's fields in
    /// declaration order, so a parsed line writes back byte for byte.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Encode`] when the encoder refuses a value.
    pub fn to_line(&self) -> Result<String, StoreError> {
        let envelope = Envelope {
            seq: self.seq,
            prev: self.prev.clone(),
            at: self.at.clone(),
            kind: self.payload.kind(),
            actor: self.actor.clone(),
            repo: self.repo.clone(),
            data: &self.payload,
        };
        serde_json::to_string(&envelope).map_err(|e| self.encode_error(e))
    }

    /// Returns the record id: `sha256:` and 64 lowercase hex over the
    /// canonical JSON (keys sorted, separators `,` and `:`, UTF-8) of the
    /// envelope without `seq` and `prev`, so one record has one id in
    /// every machine's log.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Encode`] when the encoder refuses a value.
    pub fn id(&self) -> Result<Digest, StoreError> {
        let view = IdView {
            at: &self.at,
            kind: self.payload.kind(),
            actor: &self.actor,
            repo: &self.repo,
            data: &self.payload,
        };
        let value = serde_json::to_value(&view).map_err(|e| self.encode_error(e))?;
        let mut text = String::new();
        write_canonical(&value, &mut text);
        let hex: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Digest::try_from(format!("sha256:{hex}")).map_err(|e| self.encode_error(e))
    }

    fn encode_error(&self, cause: impl fmt::Display) -> StoreError {
        StoreError::Encode {
            kind: self.payload.kind().as_str(),
            reason: cause.to_string(),
        }
    }
}

/// Appends `value` as canonical JSON. Keys are sorted here rather than
/// left to the map type, whose order a crate feature elsewhere in the
/// build could change.
fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            // Byte order of UTF-8 is code point order, the order other
            // canonical JSON writers sort by.
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(item, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            out.push_str(&value.to_string());
        }
    }
}

/// A refusal raised while reading through [`Fields`]: the path of the
/// field it is about, innermost last, and its cause.
#[derive(Debug)]
struct FieldError {
    path: Vec<String>,
    message: String,
}

impl FieldError {
    fn from_json(error: &serde_json::Error) -> Self {
        Self {
            path: Vec::new(),
            message: error.to_string(),
        }
    }

    fn into_store(self, seq: Option<u64>, prefix: &[&str]) -> StoreError {
        let path: Vec<&str> = prefix
            .iter()
            .copied()
            .chain(self.path.iter().map(String::as_str))
            .collect();
        StoreError::Record {
            seq,
            field: (!path.is_empty()).then(|| path.join(".")),
            reason: self.message,
        }
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FieldError {}

impl de::Error for FieldError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self {
            path: Vec::new(),
            message: message.to_string(),
        }
    }

    fn unknown_field(field: &str, _expected: &'static [&'static str]) -> Self {
        Self {
            path: vec![field.to_owned()],
            message: "is not a field of this record".to_owned(),
        }
    }

    fn missing_field(field: &'static str) -> Self {
        Self {
            path: vec![field.to_owned()],
            message: "is missing".to_owned(),
        }
    }
}

/// Deserialises `value` as `T`, naming the field of any refusal.
fn typed<T: DeserializeOwned>(value: Value) -> Result<T, FieldError> {
    seeded(PhantomData::<T>, value)
}

fn seeded<'de, S: DeserializeSeed<'de>>(seed: S, value: Value) -> Result<S::Value, FieldError> {
    if let Value::Object(map) = value {
        seed.deserialize(Fields::new(map))
    } else {
        seed.deserialize(value)
            .map_err(|e| FieldError::from_json(&e))
    }
}

/// A JSON object read as a map whose value refusals carry their key.
struct Fields {
    entries: serde_json::map::IntoIter,
    /// The entry whose key was read last, held until its value is read.
    key: String,
    value: Value,
}

impl Fields {
    fn new(map: Map<String, Value>) -> Self {
        Self {
            entries: map.into_iter(),
            key: String::new(),
            value: Value::Null,
        }
    }
}

impl<'de> MapAccess<'de> for Fields {
    type Error = FieldError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, FieldError> {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        let read = seed.deserialize(key.clone().into_deserializer())?;
        self.key = key;
        self.value = value;
        Ok(Some(read))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, FieldError> {
        let value = std::mem::take(&mut self.value);
        seeded(seed, value).map_err(|mut error| {
            error.path.insert(0, std::mem::take(&mut self.key));
            error
        })
    }
}

impl<'de> Deserializer<'de> for Fields {
    type Error = FieldError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, FieldError> {
        visitor.visit_map(self)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, FieldError> {
        visitor.visit_some(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct newtype_struct seq tuple tuple_struct
        map struct enum identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use eawf_model::format::{FORMAT_WRITE, FormatLock};
    use eawf_model::schema::render;
    use schemars::transform::{RecursiveTransform, Transform};
    use schemars::{Schema, SchemaGenerator};
    use serde_json::json;

    use super::*;
    use crate::log::sha256_hex;

    fn root<T: JsonSchema>() -> Schema {
        SchemaGenerator::default().into_root_schema_for::<T>()
    }

    /// The root schema of the envelope, each kind's payload and the blob
    /// reference a moved body leaves in `data`, keyed by type name. The
    /// envelope's `data` is any JSON value here, because each kind's
    /// payload is hashed under its own name.
    fn payload_schemas() -> BTreeMap<&'static str, Schema> {
        BTreeMap::from([
            ("BlobRef", root::<BlobRef>()),
            ("CriterionEvidence", root::<CriterionEvidence>()),
            ("EntityCreated", root::<EntityCreated>()),
            ("EntityEdited", root::<EntityEdited>()),
            ("EntityStatusSet", root::<EntityStatusSet>()),
            ("Envelope", root::<Envelope<Value>>()),
            ("EvidenceRecorded", root::<EvidenceRecorded>()),
            ("ImportAlias", root::<ImportAlias>()),
            ("LegacyDecisionRecord", root::<LegacyDecisionRecord>()),
            ("LegacyEntity", root::<LegacyEntity>()),
            ("LegacyRef", root::<LegacyRef>()),
            ("MemoryNoteRecord", root::<MemoryNoteRecord>()),
            ("MilestoneSealed", root::<MilestoneSealed>()),
            ("PlanSubmitted", root::<PlanSubmitted>()),
            ("RecordAppended", root::<RecordAppended>()),
            ("RunStatusSet", root::<RunStatusSet>()),
            ("SegmentOpen", root::<SegmentOpen>()),
            ("TaskStatusSet", root::<TaskStatusSet>()),
        ])
    }

    /// The lowercase hex SHA-256 over `schemas` in name order: for each,
    /// its name, a newline and its rendered schema with every
    /// `description` removed, so editing a doc comment is no format
    /// change.
    fn payload_sha256(schemas: &BTreeMap<&str, Schema>) -> String {
        let mut strip = RecursiveTransform(|schema: &mut Schema| {
            schema.remove("description");
        });
        let mut text = String::new();
        for (name, schema) in schemas {
            let mut shape = schema.clone();
            strip.transform(&mut shape);
            text.push_str(name);
            text.push('\n');
            text.push_str(&render(&shape));
        }
        sha256_hex(text.as_bytes())
    }

    /// How `payload.lock` disagrees with the payload schemas.
    #[derive(Debug, PartialEq, Eq)]
    enum LockMismatch {
        /// The lock names another format than the one this binary writes.
        Format { locked: u32 },
        /// The schemas hash to another digest than the lock records.
        Schemas { locked: String, computed: String },
    }

    fn lock_mismatch(lock: &FormatLock, schemas: &BTreeMap<&str, Schema>) -> Option<LockMismatch> {
        let computed = payload_sha256(schemas);
        if lock.format != FORMAT_WRITE {
            Some(LockMismatch::Format {
                locked: lock.format,
            })
        } else if lock.schema_sha256 != computed {
            Some(LockMismatch::Schemas {
                locked: lock.schema_sha256.clone(),
                computed,
            })
        } else {
            None
        }
    }

    /// Returns `schemas` with an optional `note` property added to the
    /// schema named `name`, as one new optional field would add it.
    fn with_note(name: &str) -> BTreeMap<&'static str, Schema> {
        let mut changed = payload_schemas();
        let properties = changed
            .get_mut(name)
            .and_then(|schema| schema.get_mut("properties"))
            .and_then(Value::as_object_mut)
            .unwrap();
        assert!(!properties.contains_key("note"));
        properties.insert("note".to_owned(), json!({"type": ["string", "null"]}));
        changed
    }

    #[test]
    fn payload_lock_matches() {
        assert_eq!(FORMAT_WRITE, 2);
        let text =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("payload.lock")).unwrap();
        let lock: FormatLock = serde_json::from_str(&text).unwrap();
        assert_eq!(
            lock_mismatch(&lock, &payload_schemas()),
            None,
            "a log record schema changed: bump FORMAT_WRITE and record the new format and digest in crates/eawf-store/payload.lock"
        );

        for name in ["SegmentOpen", "RunStatusSet"] {
            assert!(matches!(
                lock_mismatch(&lock, &with_note(name)),
                Some(LockMismatch::Schemas { .. })
            ));
        }
        assert_eq!(lock.format, 2);

        let stale = FormatLock {
            format: 1,
            schema_sha256: lock.schema_sha256.clone(),
        };
        assert_eq!(
            lock_mismatch(&stale, &payload_schemas()),
            Some(LockMismatch::Format { locked: 1 })
        );
    }

    fn stamp(key: &str) -> RequestStamp {
        RequestStamp::new("domain.track.create", key, &json!({"b": 1, "a": [true]})).unwrap()
    }

    fn line(body: Body) -> Record {
        Record {
            seq: 7,
            prev: None,
            at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned()).unwrap(),
            actor: "hub".to_owned(),
            repo: "ABC".parse().unwrap(),
            payload: Payload::Inline(body),
        }
    }

    #[test]
    fn mutation_kinds_round_trip_byte_for_byte() {
        let bodies = [
            Body::EntityCreated(EntityCreated {
                request: stamp("k-1"),
                entity: EntityRow::Track(TrackRow {
                    key: "TRK-CORE".parse().unwrap(),
                    name: "Core".to_owned(),
                    status: TrackStatus::Active,
                }),
            }),
            Body::EntityEdited(EntityEdited {
                request: stamp("k-2"),
                edit: EntityEdit::Milestone(MilestoneEdit {
                    key: "MLS-0001".parse().unwrap(),
                    title: Some("New".to_owned()),
                    description: None,
                }),
            }),
            Body::EntityStatus(EntityStatusSet {
                request: stamp("k-3"),
                entity: StatusMove::Batch(Moved {
                    key: "BAT-0001".parse().unwrap(),
                    from: BatchStatus::Planned,
                    to: BatchStatus::Active,
                }),
            }),
            Body::TaskStatus(TaskStatusSet {
                task: "ABC-0001".parse().unwrap(),
                status: TaskStatus::Planned,
                request: Some(stamp("k-6")),
            }),
            Body::RecordAppended(RecordAppended {
                request: stamp("k-4"),
                kind: AppendKind::Audit,
                record: json!({"note": "n"}),
            }),
            Body::EvidenceRecorded(EvidenceRecorded {
                request: stamp("k-5"),
                subject: ["eawf", "://ABC/task/ABC-0001"].concat().parse().unwrap(),
                kind: EvidenceKind::StoreRecord,
                summary: "s".to_owned(),
            }),
        ];
        for body in bodies {
            let kind = body.kind();
            assert_eq!(kind.stream(), Some(StreamName::State));
            let record = line(body);
            let text = record.to_line().unwrap();
            let parsed = Record::parse_line(&text).unwrap();
            assert_eq!(parsed, record, "{kind}");
            assert_eq!(parsed.to_line().unwrap(), text, "{kind}");
        }
    }

    #[test]
    fn status_records_without_a_request_keep_their_shape() {
        let record = line(Body::RunStatus(RunStatusSet {
            run: "RUN-00000001".parse().unwrap(),
            status: RunStatus::Running,
            request: None,
        }));
        let text = record.to_line().unwrap();
        assert!(!text.contains("request"), "{text}");
        assert_eq!(Record::parse_line(&text).unwrap(), record);

        let stamped = line(Body::RunStatus(RunStatusSet {
            run: "RUN-00000001".parse().unwrap(),
            status: RunStatus::Running,
            request: Some(stamp("k")),
        }));
        let text = stamped.to_line().unwrap();
        assert_eq!(Record::parse_line(&text).unwrap(), stamped);
    }

    #[test]
    fn mutation_kinds_refuse_an_unknown_field_and_an_absent_null() {
        let record = line(Body::EntityEdited(EntityEdited {
            request: stamp("k"),
            edit: EntityEdit::Track(TrackEdit {
                key: "TRK-CORE".parse().unwrap(),
                name: "Core".to_owned(),
            }),
        }));
        let mut value: Value = serde_json::from_str(&record.to_line().unwrap()).unwrap();
        value["data"]["request"]["extra"] = json!(1);
        let error = Record::parse_line(&value.to_string()).unwrap_err();
        assert!(
            matches!(&error, StoreError::Record { field: Some(field), .. } if field == "data.request.extra"),
            "{error:?}"
        );

        let milestone = line(Body::EntityEdited(EntityEdited {
            request: stamp("k"),
            edit: EntityEdit::Milestone(MilestoneEdit {
                key: "MLS-0001".parse().unwrap(),
                title: None,
                description: None,
            }),
        }));
        let mut value: Value = serde_json::from_str(&milestone.to_line().unwrap()).unwrap();
        value["data"]["edit"]["set"]
            .as_object_mut()
            .unwrap()
            .remove("title");
        assert!(
            Record::parse_line(&value.to_string()).is_err(),
            "title is present, null or not"
        );
    }

    #[test]
    fn request_stamp_digest_ignores_key_order_and_tells_requests_apart() {
        let one = RequestStamp::new("op", "k", &json!({"a": 1, "b": [1, 2]})).unwrap();
        let reordered = RequestStamp::new("op", "k", &json!({"b": [1, 2], "a": 1})).unwrap();
        let other = RequestStamp::new("op", "k", &json!({"a": 2, "b": [1, 2]})).unwrap();
        let empty = RequestStamp::new("op", "k", &json!({})).unwrap();
        assert_eq!(one.digest, reordered.digest);
        assert_ne!(one.digest, other.digest);
        assert_ne!(one.digest, empty.digest);
        assert!(one.digest.as_str().starts_with("sha256:"));
    }

    #[test]
    fn payload_lock_matches_ignores_descriptions() {
        let schemas = payload_schemas();
        let mut redocumented = schemas.clone();
        let segment_open = redocumented.get_mut("SegmentOpen").unwrap();
        segment_open.insert("description".to_owned(), json!("Another doc comment."));
        let stream = segment_open
            .get_mut("properties")
            .and_then(|properties| properties.get_mut("stream"))
            .and_then(Value::as_object_mut)
            .unwrap();
        stream.insert(
            "description".to_owned(),
            json!("Another field doc comment."),
        );
        assert_eq!(payload_sha256(&redocumented), payload_sha256(&schemas));
        assert_ne!(payload_sha256(&BTreeMap::new()), payload_sha256(&schemas));
    }
}
