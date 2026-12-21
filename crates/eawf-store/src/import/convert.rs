//! Converts the rows of a 0.7.4 tree into the local `state` stream, the
//! committed seals and the Decision file, after the key check against a
//! second tree or the repository's own state.
//!
//! [`prepare`] reads the typed legacy rows and builds every record, seal
//! and Decision row in memory, refusing before anything is written: a key
//! in both inputs of a merge, a ruling over 1,000 characters, or a legacy
//! value the new model cannot hold. [`Conversion::write_state`] then
//! appends the records through the log's writer, and
//! [`Conversion::write_committed`] writes the seals and appends the
//! Decision rows through the importer's committed-writer token. Every
//! imported text is scrubbed of personal data first; no digest enters a
//! committed file, as legacy digests and commit ids stay in the log.
//!
//! A key the new grammar refuses that must enter a committed file, such as
//! a legacy phase key `P<NN>` or a Decision key other than `D<N>`, and on
//! a hand-over every key also in the other tree, gets the next free key of
//! its kind above every key of the inputs; each such move is an
//! `import.alias` record, and every converted record uses the new key.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use eawf_layout::{CommittedWriter, Repo, RuntimeKind};
use eawf_model::decision::{DecisionBy, DecisionRow, RowOrigin, TITLE_MAX};
use eawf_model::error::ErrorCode;
use eawf_model::format::FORMAT_WRITE;
use eawf_model::keys::{
    BatchKey, CriterionKey, DecisionKey, MilestoneKey, OperatorKey, PlanRevisionKey, QuestionKey,
    TaskKey, TrackKey,
};
use eawf_model::rows::BlobRef;
use eawf_model::seal::{
    High, Imported, ImportedFrom, Outcome, Seal, SealPlan, SealTask, SealTaskStatus, UtcTimestamp,
    Version,
};
use eawf_model::urn::legacy_member_names_milestone;
use serde_json::{Value, json};

use super::journal::utc_from_unix;
use super::legacy::{
    BatchPayload, BatchRecord, DecisionPayload, Enveloped, ImportedRecord, LegacyTree,
    MigratedRecord, MilestonePayload, MilestoneRecord, ReleaseRecordV07, StateTask, TaskPayload,
    TaskRecord,
};
use super::legacy::{CommitRef, MemoryPayload};
use super::receipt::Transform;
use super::scrub::{scrub_text, scrub_value};
use crate::blob;
use crate::committed::{self, Tiers};
use crate::error::StoreError;
use crate::log::{Clock, Log, NewRecord, sha256_hex};
use crate::record::{
    AliasKind, Body, ImportAlias, Kind, LegacyDecisionRecord, LegacyEntity, LegacyRef,
    MemoryNoteRecord, Payload,
};
use crate::writer::Writer;

/// The longest ruling a Decision row holds, in characters.
const RULING_MAX: usize = 1_000;

/// What ends a legacy title shortened to fit a Decision row.
const SHORTENED: &str = "...";

/// Why a Decision row's title was shortened, as the receipt names it.
const TITLE_OVER_CAP: &str = "title over the 72-character cap";

/// The PlanRevision a seal names when the legacy tree holds no approved
/// PlanRevision for its Milestone, as for the legacy phases: no real key
/// is ever 0.
const NO_PLAN: &str = "PRV-0000";

/// The key kinds compared and renumbered, in the order they are checked.
const KINDS: [AliasKind; 5] = [
    AliasKind::Milestone,
    AliasKind::Batch,
    AliasKind::Task,
    AliasKind::Plan,
    AliasKind::Decision,
];

/// Returns the number of `key` when it has the grammar of `kind`, else
/// `None`.
fn number(kind: AliasKind, key: &str) -> Option<u32> {
    let digits = match kind {
        AliasKind::Milestone => key.parse::<MilestoneKey>().ok().map(|_| &key[4..]),
        AliasKind::Batch => key.parse::<BatchKey>().ok().map(|_| &key[4..]),
        AliasKind::Task => key.parse::<TaskKey>().ok().map(|_| &key[key.len() - 4..]),
        AliasKind::Plan => key.parse::<PlanRevisionKey>().ok().map(|_| &key[4..]),
        AliasKind::Decision => key.parse::<DecisionKey>().ok().map(|_| &key[1..]),
    };
    digits.and_then(|digits| digits.parse().ok())
}

/// Returns the key of `kind` numbered `number`, with `code` as a Task
/// key's project; `None` past the four digits of a fixed-width kind.
fn key_for(kind: AliasKind, number: u32, code: &str) -> Option<String> {
    let fixed = |prefix: &str| (number <= 9_999).then(|| format!("{prefix}{number:04}"));
    match kind {
        AliasKind::Milestone => fixed("MLS-"),
        AliasKind::Batch => fixed("BAT-"),
        AliasKind::Task => fixed(&format!("{code}-")),
        AliasKind::Plan => fixed("PRV-"),
        AliasKind::Decision => Some(format!("D{number}")),
    }
}

/// One key found in both inputs of a merge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Collision {
    /// The key's kind.
    pub kind: AliasKind,
    /// The key.
    pub key: String,
}

impl fmt::Display for Collision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind, self.key)
    }
}

/// Why a tree cannot be converted; nothing is written.
#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    /// A legacy Decision's ruling is over 1,000 characters.
    #[error("ruling_too_long: {key} {length} characters")]
    RulingTooLong {
        /// The Decision's key in the legacy tree.
        key: String,
        /// The ruling's length in characters.
        length: usize,
    },
    /// A merge finds keys in both the legacy tree and the repository.
    #[error(
        "import_key_collision: {} keys are in both trees: {}; nothing was written",
        keys.len(),
        keys.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    )]
    KeyCollision {
        /// Each key in both inputs, in kind and key order.
        keys: Vec<Collision>,
    },
    /// A legacy value the new model cannot hold.
    #[error("{subject}: {reason}")]
    Unconvertible {
        /// The legacy row, such as `milestone MLS-<NNNN>`.
        subject: String,
        /// What the new model refuses.
        reason: String,
    },
    /// A write failed or the store refused a row.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ConvertError {
    /// Returns the refusal code this error carries; its exit status follows
    /// from [`ErrorCode::exit`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::RulingTooLong { .. } => ErrorCode::RulingTooLong,
            Self::KeyCollision { .. } => ErrorCode::ImportKeyCollision,
            Self::Unconvertible { .. } => ErrorCode::SchemaValidationFailed,
            Self::Store(error) => error.code(),
        }
    }
}

/// What the converted tree meets.
#[derive(Debug, Clone, Copy)]
pub enum Counterpart<'a> {
    /// A 0.7 repository converted on its own.
    Alone,
    /// A 0.7 repository converted at the hand-over: each Milestone, Batch,
    /// Task or PlanRevision key also in this `--from` tree is renumbered.
    HandOver(&'a LegacyTree),
    /// The repository's own state at a cutover merge: any key in both
    /// refuses the conversion.
    Merge(&'a Tiers),
}

/// A converted tree, built in memory and not yet written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversion {
    aliases: Vec<ImportAlias>,
    seals: Vec<Seal>,
    decisions: Vec<DecisionRow>,
    records: Vec<Body>,
    /// The PlanRevision bodies the records cite as blobs.
    blobs: Vec<Vec<u8>>,
    transforms: Vec<Transform>,
}

impl Conversion {
    /// The keys moved, in kind and old key order.
    #[must_use]
    pub fn aliases(&self) -> &[ImportAlias] {
        &self.aliases
    }

    /// The legacy values changed to fit the new model, in Decision key
    /// order.
    #[must_use]
    pub fn transforms(&self) -> &[Transform] {
        &self.transforms
    }

    /// The number of seals: one per COMPLETED Milestone.
    #[must_use]
    pub fn seal_count(&self) -> usize {
        self.seals.len()
    }

    /// The number of Decision rows: one per ACTIVE or SUPERSEDED Decision.
    #[must_use]
    pub fn decision_count(&self) -> usize {
        self.decisions.len()
    }

    /// Appends every state record through a writer on `log`, after the
    /// PlanRevision bodies they cite are stored as blobs, and stops the
    /// writer, which releases the log. Nothing reaches the `run` stream.
    ///
    /// # Errors
    ///
    /// Returns [`ConvertError::Store`] with the writer's refusal or the
    /// failed blob or group write; the records of earlier groups stay.
    pub fn write_state<C: Clock + Send + 'static>(
        &self,
        repo: &Repo,
        log: Log<C>,
    ) -> Result<(), ConvertError> {
        let dir = repo
            .runtime(RuntimeKind::Blobs)
            .map_err(|e| StoreError::io(&repo.main_root, &e))?;
        for body in &self.blobs {
            blob::write(&dir, Kind::LegacyEntity, body)?;
        }
        let writer = Writer::spawn(log, ())?;
        let appended = self.records.chunks(RECORD_CHUNK).try_for_each(|chunk| {
            let pending = chunk
                .iter()
                .map(|body| {
                    writer.submit(NewRecord {
                        actor: IMPORT_ACTOR.to_owned(),
                        body: body.clone(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            pending
                .into_iter()
                .try_for_each(|answer| answer.wait().map(drop))
        });
        writer.stop();
        Ok(appended?)
    }

    /// Writes one seal per COMPLETED Milestone and appends the Decision
    /// rows in key order, both through the importer's token. A seal is
    /// written once; an existing one is never rewritten.
    ///
    /// # Errors
    ///
    /// Returns [`ConvertError::Store`] with
    /// [`StoreError::CommittedWriteRefused`] when a seal exists, and with
    /// [`StoreError::Io`] when a file cannot be written; seals written
    /// before the failure stay.
    pub fn write_committed(&self, repo: &Repo) -> Result<(), ConvertError> {
        let writer = CommittedWriter::import();
        for seal in &self.seals {
            committed::write_seal(repo, seal, &writer)?;
        }
        committed::append_decisions(repo, &self.decisions, &writer)?;
        Ok(())
    }
}

/// Converts `tree` in memory: checks its keys against `counterpart`, moves
/// the keys that must move, and builds every state record, seal and
/// Decision row, each imported text scrubbed.
///
/// # Errors
///
/// [`ConvertError::KeyCollision`] when a merge finds keys in both inputs,
/// [`ConvertError::RulingTooLong`] for a ruling over 1,000 characters,
/// and [`ConvertError::Unconvertible`] for a row the new model refuses,
/// such as a Milestone with no Track. A Decision title over 72 characters
/// is shortened in its Decision row, not refused.
pub fn prepare(
    tree: &LegacyTree,
    counterpart: Counterpart<'_>,
) -> Result<Conversion, ConvertError> {
    let rows = Rows::gather(tree);
    let own = rows.keys();
    let mut others = Vec::new();
    let mut renumber: BTreeMap<AliasKind, BTreeSet<String>> = BTreeMap::new();
    match counterpart {
        Counterpart::Alone => {}
        Counterpart::HandOver(from) => {
            let theirs = Rows::gather(from).keys();
            for kind in [
                AliasKind::Milestone,
                AliasKind::Batch,
                AliasKind::Task,
                AliasKind::Plan,
            ] {
                let shared = own[&kind].intersection(&theirs[&kind]).cloned();
                renumber.entry(kind).or_default().extend(shared);
            }
            others.push(theirs);
        }
        Counterpart::Merge(tiers) => {
            let theirs = existing_keys(tiers);
            let keys: Vec<Collision> = KINDS
                .into_iter()
                .flat_map(|kind| {
                    own[&kind]
                        .intersection(&theirs[&kind])
                        .map(move |key| Collision {
                            kind,
                            key: key.clone(),
                        })
                })
                .collect();
            if !keys.is_empty() {
                return Err(ConvertError::KeyCollision { keys });
            }
            others.push(theirs);
        }
    }
    for (kind, key) in rows.ungrammatical() {
        renumber.entry(kind).or_default().insert(key);
    }
    let aliases = allocate(&renumber, &own, &others, &tree.project.code)?;
    let names = Names::new(&aliases);
    let mut high = high(&own, &others, &aliases, &rows);
    if let Counterpart::Merge(tiers) = counterpart {
        for seal in &tiers.seals {
            high = max_high(high, seal.high);
        }
    }
    let (decisions, transforms) = rows.decision_rows(&names)?;
    let seals = rows.seals(tree, &names, high)?;
    let (records, blobs) = rows.records(tree, &names, &aliases)?;
    Ok(Conversion {
        aliases,
        seals,
        decisions,
        records,
        blobs,
        transforms,
    })
}

/// The latest legacy row of each entity the conversion reads, by legacy
/// key: the generation document's row where it holds one, else the last
/// ledger row.
#[derive(Debug, Default)]
struct Rows {
    milestones: BTreeMap<String, MilestoneRow>,
    batches: BTreeMap<String, BatchRow>,
    tasks: BTreeMap<String, TaskRow>,
    plans: BTreeMap<String, PlanRow>,
    decisions: BTreeMap<String, DecisionView>,
    /// Question keys: pending action ids and open question keys.
    questions: BTreeSet<String>,
    /// The Track of the generation document, which a legacy phase serves.
    track: Option<String>,
    /// Release records with status `released`, in file order: version and
    /// membership references.
    releases: Vec<(String, Vec<String>)>,
    /// The values that hold legacy commit hashes and digests.
    hashes: Vec<Hashes>,
}

#[derive(Debug, Clone)]
struct MilestoneRow {
    status: String,
    track: Option<String>,
    batches: Vec<String>,
    /// The latest time the legacy row records: its update, close or
    /// creation.
    updated_at: Option<String>,
    /// The release a legacy phase names.
    release: Option<String>,
    /// The fields its state record carries.
    row: Value,
}

#[derive(Debug, Clone)]
struct BatchRow {
    milestone: Option<String>,
    tasks: Vec<String>,
    row: Value,
}

#[derive(Debug, Clone)]
struct TaskRow {
    status: String,
    batch: Option<String>,
    criteria: usize,
    row: Value,
}

#[derive(Debug, Clone)]
struct PlanRow {
    status: String,
    milestone: Option<String>,
    approved_at: Option<String>,
    parent: Option<String>,
    body: Value,
    /// Every field but the body, which goes to a blob.
    row: Value,
}

#[derive(Debug, Clone)]
struct DecisionView {
    /// The effective status in uppercase: a carried-over row's own status
    /// is `imported`, and its Decision's status is the nested one.
    status: String,
    title: String,
    ruling: String,
    at: String,
    by: Option<String>,
    supersedes: Option<String>,
    superseded_by: Option<String>,
    row: Value,
}

/// A value of a legacy row that holds commit hashes or digests, read for
/// its legacy references.
#[derive(Debug, Clone)]
struct Hashes {
    collection: &'static str,
    key: String,
    field: &'static str,
    value: Value,
}

/// The key a reference names: the last path segment of a URN, without a
/// fragment; a bare key is returned as it is.
fn key_of(reference: &str) -> &str {
    let path = reference.split('#').next().unwrap_or(reference);
    path.rsplit('/').next().unwrap_or(path)
}

fn text_at<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn texts_at(value: &Value, field: &str) -> Vec<String> {
    value
        .get(field)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| key_of(item).to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn count_at(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

fn keys_of(references: &[String]) -> Vec<String> {
    references.iter().map(|r| key_of(r).to_owned()).collect()
}

/// A migrated 0.6 row whole, with `status`, the effective status its
/// 0.7.4 envelope recorded, as the one added field.
fn migrated_row(status: &str, r: &MigratedRecord) -> Value {
    json!({
        "status": status,
        "annotations": r.annotations,
        "continuation": r.continuation,
        "criteria": r.criteria,
        "deferred_fields": r.deferred_fields,
        "ledger_annotations": r.ledger_annotations,
        "legacy_refs": r.legacy_refs,
        "legacy_session_ref": r.legacy_session_ref,
        "lifecycle": r.lifecycle,
        "minted_runs": r.minted_runs,
        "obsolete": r.obsolete,
        "origin": r.origin,
        "record": r.record,
        "resolution": r.resolution,
        "source_collection": r.source_collection,
        "target": r.target,
        "target_status": r.target_status,
        "unreachable_shas": r.unreachable_shas,
    })
}

impl MilestoneRow {
    fn native(status: &str, m: &MilestoneRecord) -> Self {
        Self {
            status: status.to_owned(),
            track: Some(key_of(&m.primary_track_ref).to_owned()),
            batches: keys_of(&m.required_batch_refs),
            updated_at: Some(m.updated_at.clone()),
            release: None,
            row: json!({
                "acceptance_bundle_revision": m.acceptance_bundle_revision,
                "acceptance_journey": m.acceptance_journey,
                "accepted_binding": m.accepted_binding,
                "appetite": m.appetite,
                "contributing_track_refs": m.contributing_track_refs,
                "created_at": m.created_at,
                "description": m.description,
                "exclusions": m.exclusions,
                "key": m.key,
                "origin": m.origin,
                "outcome": m.outcome,
                "primary_track_ref": m.primary_track_ref,
                "required_batch_refs": m.required_batch_refs,
                "revision": m.revision,
                "status": status,
                "target_date": m.target_date,
                "title": m.title,
                "uid": m.uid,
                "updated_at": m.updated_at,
                "urn": m.urn,
            }),
        }
    }

    fn legacy(status: &str, record: &MigratedRecord) -> Self {
        let refs = &record.legacy_refs;
        Self {
            status: status.to_owned(),
            track: None,
            batches: texts_at(&record.record, "required_batch_refs"),
            updated_at: text_at(refs, "closed_at")
                .or_else(|| text_at(&record.record, "created_at"))
                .map(str::to_owned),
            release: text_at(refs, "release").map(str::to_owned),
            row: migrated_row(status, record),
        }
    }
}

impl BatchRow {
    fn native(status: &str, b: &BatchRecord) -> Self {
        Self {
            milestone: Some(key_of(&b.milestone_ref).to_owned()),
            tasks: keys_of(&b.task_refs),
            row: json!({
                "created_at": b.created_at,
                "current_head_binding": b.current_head_binding,
                "failure": b.failure,
                "key": b.key,
                "milestone_ref": b.milestone_ref,
                "origin": b.origin,
                "repository_ref": b.repository_ref,
                "revision": b.revision,
                "status": status,
                "target_branch": b.target_branch,
                "task_refs": b.task_refs,
                "title": b.title,
                "uid": b.uid,
                "updated_at": b.updated_at,
                "urn": b.urn,
            }),
        }
    }
}

impl TaskRow {
    fn native(status: &str, t: &TaskRecord) -> Self {
        Self {
            status: status.to_owned(),
            batch: t.batch_ref.as_deref().map(|k| key_of(k).to_owned()),
            criteria: count_at(&t.criteria),
            row: json!({
                "active_run_ref": t.active_run_ref,
                "batch_ref": t.batch_ref,
                "claimed_by": t.claimed_by,
                "contract_revision": t.contract_revision,
                "created_at": t.created_at,
                "criteria": t.criteria,
                "depends_on": t.depends_on,
                "description": t.description,
                "due_scope": t.due_scope,
                "effort": t.effort,
                "exclusive": t.exclusive,
                "first_claimed_at": t.first_claimed_at,
                "integrated_binding": t.integrated_binding,
                "intent": t.intent,
                "key": t.key,
                "origin": t.origin,
                "priority": t.priority,
                "revision": t.revision,
                "role": t.role,
                "status": status,
                "title": t.title,
                "uid": t.uid,
                "updated_at": t.updated_at,
                "urn": t.urn,
                "write_claims": t.write_claims,
            }),
        }
    }

    fn legacy(status: &str, record: &MigratedRecord) -> Self {
        Self {
            status: status.to_owned(),
            batch: text_at(&record.record, "batch_ref").map(|key| key_of(key).to_owned()),
            criteria: count_at(&record.criteria),
            row: migrated_row(status, record),
        }
    }
}

impl Rows {
    fn hashes(
        &mut self,
        collection: &'static str,
        key: &str,
        field: &'static str,
        value: impl Into<Option<Value>>,
    ) {
        if let Some(value) = value.into() {
            self.hashes.push(Hashes {
                collection,
                key: key.to_owned(),
                field,
                value,
            });
        }
    }

    fn gather(tree: &LegacyTree) -> Self {
        let mut rows = Self::default();
        let mut accepted: BTreeMap<String, String> = BTreeMap::new();
        for row in tree.ledgers.milestone.sources.iter().flat_map(|s| &s.rows) {
            match &row.payload {
                MilestonePayload::Milestone(m) => {
                    rows.milestones
                        .insert(row.record_key.clone(), MilestoneRow::native(&row.status, m));
                    rows.hashes(
                        "milestone",
                        &row.record_key,
                        "accepted_binding",
                        m.accepted_binding.clone(),
                    );
                }
                MilestonePayload::Legacy(record) if record.target == "milestone" => {
                    rows.milestones.insert(
                        row.record_key.clone(),
                        MilestoneRow::legacy(&row.status, record),
                    );
                }
                MilestonePayload::AcceptanceBundle(bundle) => {
                    let key = key_of(&bundle.milestone_ref).to_owned();
                    rows.hashes(
                        "milestone",
                        &key,
                        "acceptance_bundle",
                        json!({
                            "accepted_binding": bundle.accepted_binding,
                            "supersedes_digest": bundle.supersedes_digest,
                        }),
                    );
                    accepted.insert(key, bundle.sealed_at.clone());
                }
                MilestonePayload::Legacy(_) | MilestonePayload::Readmission(_) => {}
            }
        }
        for (key, m) in &tree.document.milestone {
            rows.milestones
                .insert(key.clone(), MilestoneRow::native(&m.status, m));
            rows.hashes(
                "milestone",
                key,
                "accepted_binding",
                m.accepted_binding.clone(),
            );
        }
        // An acceptance bundle seals the Milestone after its last update,
        // so its time is the better approval time.
        for (key, sealed_at) in accepted {
            if let Some(milestone) = rows.milestones.get_mut(&key) {
                milestone.updated_at = Some(sealed_at);
            }
        }
        for row in tree.ledgers.batch.sources.iter().flat_map(|s| &s.rows) {
            let batch = match &row.payload {
                BatchPayload::Batch(b) => {
                    rows.hashes(
                        "batch",
                        &row.record_key,
                        "current_head_binding",
                        b.current_head_binding.clone(),
                    );
                    BatchRow::native(&row.status, b)
                }
                BatchPayload::Legacy(record) if record.target == "batch" => BatchRow {
                    milestone: text_at(&record.record, "milestone_ref")
                        .map(|k| key_of(k).to_owned()),
                    tasks: texts_at(&record.record, "task_refs"),
                    row: migrated_row(&row.status, record),
                },
                BatchPayload::Generation(g) => {
                    let value = json!({
                        "diff_digest": g.diff_digest,
                        "patch_digest": g.patch_digest,
                        "tree_digest": g.tree_digest,
                        "integrated_revision": g.integrated_revision,
                        "source_base": g.source_base,
                        "target_base": g.target_base,
                    });
                    rows.hashes("batch", key_of(&g.batch_ref), "generation", value);
                    continue;
                }
                BatchPayload::Adoption(a) => {
                    let value = json!({
                        "base_commit": a.base_commit,
                        "head_sha": a.head_sha,
                        "parent_sha": a.parent_sha,
                        "target_head_sha": a.target_head_sha,
                        "tree_sha": a.tree_sha,
                    });
                    rows.hashes("batch", key_of(&a.batch_ref), "adoption", value);
                    continue;
                }
                BatchPayload::Landed(l) => {
                    let value = json!({
                        "matched_head_sha": l.matched_head_sha,
                        "awaited_head_sha": l.awaited_head_sha,
                    });
                    rows.hashes("batch", key_of(&l.batch_ref), "landed", value);
                    continue;
                }
                BatchPayload::Legacy(_) => continue,
            };
            rows.batches.insert(row.record_key.clone(), batch);
        }
        for (key, b) in &tree.document.batch {
            rows.batches
                .insert(key.clone(), BatchRow::native(&b.status, b));
            rows.hashes(
                "batch",
                key,
                "current_head_binding",
                b.current_head_binding.clone(),
            );
        }
        for row in tree.ledgers.task.sources.iter().flat_map(|s| &s.rows) {
            let task = match &row.payload {
                TaskPayload::Task(t) => {
                    rows.hashes(
                        "task",
                        &row.record_key,
                        "integrated_binding",
                        t.integrated_binding.clone(),
                    );
                    TaskRow::native(&row.status, t)
                }
                TaskPayload::Legacy(record) => TaskRow::legacy(&row.status, record),
                TaskPayload::LegacyContinued(continued) => {
                    let mut task = TaskRow::legacy(&row.status, &continued.payload);
                    let continuation = json!({
                        "continuation": continued.continuation,
                        "recorded_at": continued.recorded_at,
                        "status": continued.status,
                    });
                    task.row = with(task.row, "continued", continuation);
                    task
                }
                TaskPayload::Release(_) => continue,
            };
            rows.tasks.insert(row.record_key.clone(), task);
        }
        for (key, task) in &tree.document.task {
            let task = match task {
                StateTask::Enveloped(envelope) => {
                    let mut task = TaskRow::legacy(&envelope.status, &envelope.payload);
                    task.row = with(task.row, "recorded_at", json!(envelope.recorded_at));
                    task
                }
                StateTask::Continued(continued) => {
                    let mut task = TaskRow::legacy(&continued.status, &continued.payload);
                    let continuation = json!({
                        "continuation": continued.continuation,
                        "recorded_at": continued.recorded_at,
                        "status": continued.status,
                    });
                    task.row = with(task.row, "continued", continuation);
                    task
                }
                StateTask::Bare(t) => {
                    rows.hashes(
                        "task",
                        key,
                        "integrated_binding",
                        t.integrated_binding.clone(),
                    );
                    TaskRow::native(&t.status, t)
                }
            };
            rows.tasks.insert(key.clone(), task);
        }
        for (key, plan) in &tree.document.plan_revision {
            rows.hashes(
                "plan_revision",
                key,
                "revision",
                json!({
                    "content_digest": plan.content_digest,
                    "head_bindings": plan.head_bindings,
                    "approval": plan.approval,
                }),
            );
            rows.plans.insert(
                key.clone(),
                PlanRow {
                    status: plan.status.clone(),
                    milestone: text_at(&plan.body, "milestone_urn").map(|k| key_of(k).to_owned()),
                    approved_at: plan
                        .approval
                        .as_ref()
                        .and_then(|approval| text_at(approval, "approved_at"))
                        .map(str::to_owned),
                    parent: plan.parent_key.clone(),
                    body: plan.body.clone(),
                    row: json!({
                        "approval": plan.approval,
                        "author": plan.author,
                        "base_state_revision": plan.base_state_revision,
                        "content_digest": plan.content_digest,
                        "created_at": plan.created_at,
                        "head_bindings": plan.head_bindings,
                        "key": plan.key,
                        "parent_key": plan.parent_key,
                        "policy_revision": plan.policy_revision,
                        "provider_tuple": plan.provider_tuple,
                        "revision": plan.revision,
                        "status": plan.status,
                        "updated_at": plan.updated_at,
                    }),
                },
            );
        }
        for row in tree.ledgers.decision.sources.iter().flat_map(|s| &s.rows) {
            let (key, view) = match &row.payload {
                DecisionPayload::Decision(wrapped) => {
                    let d = &wrapped.payload;
                    (
                        d.key.clone(),
                        DecisionView {
                            status: d.status.to_ascii_uppercase(),
                            title: d.title.clone(),
                            ruling: d.decision.clone(),
                            at: d
                                .ratified_at
                                .clone()
                                .unwrap_or_else(|| d.created_at.clone()),
                            by: d.ratified_by.clone(),
                            supersedes: d.supersedes.as_deref().map(|k| key_of(k).to_owned()),
                            superseded_by: d.superseded_by.as_deref().map(|k| key_of(k).to_owned()),
                            row: json!({
                                "status": d.status,
                                "title": d.title,
                                "decision": d.decision,
                                "rationale": d.rationale,
                                "alternatives": d.alternatives,
                                "chosen_option_key": d.chosen_option_key,
                                "consequences": d.consequences,
                                "effective_policy_revision": d.effective_policy_revision,
                                "hypothesis_refs": d.hypothesis_refs,
                                "key": d.key,
                                "no_alternative_reason": d.no_alternative_reason,
                                "evidence_refs": d.evidence_refs,
                                "resolved_question_refs": d.resolved_question_refs,
                                "scope_ref": d.scope_ref,
                                "created_at": d.created_at,
                                "ratified_at": d.ratified_at,
                                "ratified_by": d.ratified_by,
                                "supersedes": d.supersedes,
                                "superseded_by": d.superseded_by,
                            }),
                        },
                    )
                }
                DecisionPayload::Legacy(imported) => {
                    let d = &imported.payload;
                    (
                        d.id.clone(),
                        DecisionView {
                            status: d.status.to_ascii_uppercase(),
                            title: d.title.clone(),
                            ruling: d.description.clone().unwrap_or_default(),
                            at: d.created_at.clone(),
                            by: None,
                            supersedes: None,
                            superseded_by: d.superseded_by.as_deref().map(|k| key_of(k).to_owned()),
                            row: json!({
                                "status": d.status,
                                "title": d.title,
                                "description": d.description,
                                "id": d.id,
                                "rationale": d.rationale,
                                "alternatives": d.alternatives,
                                "consequences": d.consequences,
                                "scope_id": d.scope_id,
                                "created_at": d.created_at,
                                "obsoleted_at": d.obsoleted_at,
                                "superseded_by": d.superseded_by,
                            }),
                        },
                    )
                }
            };
            rows.decisions.insert(key, view);
        }
        rows.questions
            .extend(tree.document.pending_action.keys().cloned());
        rows.questions
            .extend(tree.document.open_question.keys().cloned());
        rows.track = tree.document.track.keys().next().cloned();
        for (key, repository) in &tree.document.repository {
            rows.hashes("repository", key, "head_sha", json!(repository.head_sha));
        }
        if let Some(source) = &tree.releases.record {
            for row in &source.rows {
                if row.payload.status == "released" {
                    rows.releases.push((
                        row.payload.version.clone(),
                        row.payload.membership_refs.clone(),
                    ));
                }
            }
        }
        rows
    }

    /// Every key of each kind the tree holds or references.
    fn keys(&self) -> BTreeMap<AliasKind, BTreeSet<String>> {
        let mut keys: BTreeMap<AliasKind, BTreeSet<String>> = KINDS
            .into_iter()
            .map(|kind| (kind, BTreeSet::new()))
            .collect();
        let mut add = |kind: AliasKind, key: &str| {
            if let Some(set) = keys.get_mut(&kind) {
                set.insert(key.to_owned());
            }
        };
        for (key, milestone) in &self.milestones {
            add(AliasKind::Milestone, key);
            milestone
                .batches
                .iter()
                .for_each(|b| add(AliasKind::Batch, b));
        }
        for (key, batch) in &self.batches {
            add(AliasKind::Batch, key);
            batch
                .milestone
                .iter()
                .for_each(|m| add(AliasKind::Milestone, m));
            batch.tasks.iter().for_each(|t| add(AliasKind::Task, t));
        }
        for (key, task) in &self.tasks {
            add(AliasKind::Task, key);
            task.batch.iter().for_each(|b| add(AliasKind::Batch, b));
        }
        for (key, plan) in &self.plans {
            add(AliasKind::Plan, key);
            plan.milestone
                .iter()
                .for_each(|m| add(AliasKind::Milestone, m));
        }
        for key in self.decisions.keys() {
            add(AliasKind::Decision, key);
        }
        keys
    }

    /// The COMPLETED Milestones, by legacy key.
    fn completed(&self) -> impl Iterator<Item = (&String, &MilestoneRow)> {
        self.milestones
            .iter()
            .filter(|(_, milestone)| milestone.status == "COMPLETED")
    }

    /// The Batches of `milestone` in key order: those it requires and those
    /// that name it.
    fn batches_of(&self, key: &str, milestone: &MilestoneRow) -> BTreeSet<String> {
        let mut batches: BTreeSet<String> = milestone.batches.iter().cloned().collect();
        batches.extend(
            self.batches
                .iter()
                .filter(|(_, batch)| batch.milestone.as_deref() == Some(key))
                .map(|(batch, _)| batch.clone()),
        );
        batches
    }

    /// The Tasks of `batch` in key order: those it lists and those that
    /// name it.
    fn tasks_of(&self, batch: &str) -> BTreeSet<String> {
        let mut tasks: BTreeSet<String> = self
            .batches
            .get(batch)
            .map(|row| row.tasks.iter().cloned().collect())
            .unwrap_or_default();
        tasks.extend(
            self.tasks
                .iter()
                .filter(|(_, task)| task.batch.as_deref() == Some(batch))
                .map(|(task, _)| task.clone()),
        );
        tasks
    }

    /// The Decisions that get a Decision row: ACTIVE and SUPERSEDED.
    fn ruled(&self) -> impl Iterator<Item = (&String, &DecisionView)> {
        self.decisions
            .iter()
            .filter(|(_, d)| matches!(d.status.as_str(), "ACTIVE" | "SUPERSEDED"))
    }

    /// The keys that enter a seal or the Decision file but break the new
    /// grammar of their kind.
    fn ungrammatical(&self) -> Vec<(AliasKind, String)> {
        let mut keys = Vec::new();
        let mut check = |kind: AliasKind, key: &str| {
            if number(kind, key).is_none() {
                keys.push((kind, key.to_owned()));
            }
        };
        for (key, milestone) in self.completed() {
            check(AliasKind::Milestone, key);
            for batch in self.batches_of(key, milestone) {
                check(AliasKind::Batch, &batch);
                for task in self.tasks_of(&batch) {
                    check(AliasKind::Task, &task);
                }
            }
        }
        for (key, _) in self.ruled() {
            check(AliasKind::Decision, key);
        }
        keys
    }

    /// One Decision row per ACTIVE or SUPERSEDED Decision, in key order.
    fn decision_rows(
        &self,
        names: &Names,
    ) -> Result<(Vec<DecisionRow>, Vec<Transform>), ConvertError> {
        let mut rows = Vec::new();
        let mut transforms = Vec::new();
        for (old, view) in self.ruled() {
            let length = view.ruling.chars().count();
            if length > RULING_MAX {
                return Err(ConvertError::RulingTooLong {
                    key: old.clone(),
                    length,
                });
            }
            let subject = || format!("decision {old}");
            let key: DecisionKey = parse_key(names.get(AliasKind::Decision, old), subject)?;
            let mut supersedes: BTreeSet<String> = view.supersedes.iter().cloned().collect();
            supersedes.extend(
                self.decisions
                    .iter()
                    .filter(|(_, d)| d.superseded_by.as_deref() == Some(old.as_str()))
                    .map(|(superseded, _)| superseded.clone()),
            );
            let supersedes = supersedes
                .iter()
                .filter_map(|superseded| names.get(AliasKind::Decision, superseded).parse().ok())
                .collect();
            let by = view
                .by
                .as_deref()
                .and_then(|by| by.parse::<OperatorKey>().ok())
                .map_or(DecisionBy::LegacyOperator, DecisionBy::Operator);
            let title = scrub_text(&view.title);
            let original_length = title.chars().count();
            if original_length > TITLE_MAX {
                transforms.push(Transform {
                    key: key.to_string(),
                    field: "title".to_owned(),
                    original_length,
                    reason: TITLE_OVER_CAP.to_owned(),
                });
            }
            let row = DecisionRow {
                key,
                at: utc_seconds(&view.at, subject)?,
                title: row_title(&title),
                ruling: scrub_text(&view.ruling),
                supersedes,
                by,
            };
            row.to_line(RowOrigin::Importer)
                .map_err(|error| unconvertible(subject(), error.message))?;
            rows.push(row);
        }
        rows.sort_by_key(|row| number(AliasKind::Decision, row.key.as_str()));
        transforms.sort_by_key(|transform| number(AliasKind::Decision, &transform.key));
        Ok((rows, transforms))
    }

    /// One seal per COMPLETED Milestone, in new key order.
    fn seals(
        &self,
        tree: &LegacyTree,
        names: &Names,
        high: High,
    ) -> Result<Vec<Seal>, ConvertError> {
        let mut seals = Vec::new();
        for (old, milestone) in self.completed() {
            let subject = || format!("milestone {old}");
            let key: MilestoneKey = parse_key(names.get(AliasKind::Milestone, old), subject)?;
            let track = milestone
                .track
                .clone()
                .or_else(|| self.track.clone())
                .ok_or_else(|| unconvertible(subject(), "names no Track"))?;
            let mut batches = Vec::new();
            let mut tasks = Vec::new();
            for batch in self.batches_of(old, milestone) {
                let batch_key: BatchKey = parse_key(names.get(AliasKind::Batch, &batch), subject)?;
                let mut members = Vec::new();
                for task in self.tasks_of(&batch) {
                    let task_key: TaskKey = parse_key(names.get(AliasKind::Task, &task), subject)?;
                    tasks.push(seal_task(task_key.clone(), self.tasks.get(&task)));
                    members.push(task_key);
                }
                batches.push((batch_key, members));
            }
            tasks.sort_by(|a, b| a.key.as_str().cmp(b.key.as_str()));
            tasks.dedup_by(|a, b| a.key == b.key);
            let plan = self.plan_of(old, milestone, names, subject)?;
            seals.push(Seal {
                format: FORMAT_WRITE,
                milestone: key,
                track: parse_key::<TrackKey>(track, subject)?,
                plan,
                tasks,
                approvals: Vec::new(),
                corrections: Vec::new(),
                abandoned: Vec::new(),
                high,
                imported: Some(Imported {
                    from: ImportedFrom::Eawf074,
                    version: self.version_of(old, milestone, &tree.project.code),
                    batches,
                }),
            });
        }
        for seal in &seals {
            seal.to_pretty().map_err(|error| {
                unconvertible(format!("seal {}", seal.milestone), error.message)
            })?;
        }
        seals.sort_by(|a, b| a.milestone.as_str().cmp(b.milestone.as_str()));
        Ok(seals)
    }

    /// The applied PlanRevision of `milestone`: the approved PlanRevision
    /// for it with the latest approval, an APPLIED one first. Without one
    /// the seal names no real PlanRevision and the Milestone's last time
    /// stands for the approval.
    fn plan_of(
        &self,
        old: &str,
        milestone: &MilestoneRow,
        names: &Names,
        subject: impl Fn() -> String,
    ) -> Result<SealPlan, ConvertError> {
        let chosen = self
            .plans
            .iter()
            .filter(|(_, plan)| plan.milestone.as_deref() == Some(old))
            .filter_map(|(key, plan)| {
                plan.approved_at
                    .as_ref()
                    .map(|at| (plan.status == "APPLIED", at, key))
            })
            .max();
        let (revision, approved_at) = match chosen {
            Some((_, at, key)) => (names.get(AliasKind::Plan, key), at.clone()),
            None => (
                NO_PLAN.to_owned(),
                milestone
                    .updated_at
                    .clone()
                    .ok_or_else(|| unconvertible(subject(), "records no time"))?,
            ),
        };
        Ok(SealPlan {
            revision: parse_key(revision, &subject)?,
            approved_at: utc_seconds(&approved_at, &subject)?,
        })
    }

    /// The released version that shipped `milestone`: the release a legacy
    /// phase names, or the first released record whose membership names
    /// the Milestone of this project. `None` when no record names it or
    /// its version has no semantic-version spelling.
    fn version_of(&self, old: &str, milestone: &MilestoneRow, code: &str) -> Option<Version> {
        let named = milestone.release.clone().or_else(|| {
            self.releases
                .iter()
                .find(|(_, members)| {
                    members
                        .iter()
                        .any(|member| legacy_member_names_milestone(member, old, code))
                })
                .map(|(version, _)| version.clone())
        })?;
        legacy_version(&named)
    }
}

/// The PlanRevision statuses that close a revision; any other status at
/// import marks a stale revision, which is recorded SUPERSEDED.
const CLOSED_PLAN: [&str; 4] = ["APPLIED", "SUPERSEDED", "REJECTED", "CANCELLED"];

/// The field an entity row gains beside its legacy fields: the keys it
/// references after any alias, and for a PlanRevision the status and
/// reason it takes in the new layout.
const CONVERTED: &str = "converted";

/// The actor of every record the importer appends.
const IMPORT_ACTOR: &str = "import";

/// The most records queued on the writer before their answers are awaited,
/// well below its queue's bound.
const RECORD_CHUNK: usize = 1_024;

/// Returns `title` as a Decision row holds it: unchanged when it has at
/// most [`TITLE_MAX`] characters, else cut after its last whole word that
/// leaves room for [`SHORTENED`], which ends it. 0.7.4 set no cap on a
/// title; the full title stays in the Decision's `legacy.decision` record.
fn row_title(title: &str) -> String {
    if title.chars().count() <= TITLE_MAX {
        return title.to_owned();
    }
    let room = TITLE_MAX - SHORTENED.len();
    let head: String = title.chars().take(room).collect();
    let next_is_space = title.chars().nth(room).is_some_and(char::is_whitespace);
    let kept = match head.rfind(char::is_whitespace) {
        Some(at) if !next_is_space && at > 0 => &head[..at],
        _ => head.as_str(),
    };
    format!("{}{SHORTENED}", kept.trim_end())
}

/// The last row of the release record store whose status is `released`;
/// `None` when the tree released nothing.
pub(crate) fn last_release(tree: &LegacyTree) -> Option<&ReleaseRecordV07> {
    tree.releases
        .record
        .as_ref()?
        .rows
        .iter()
        .rev()
        .map(|row| &row.payload)
        .find(|record| record.status == "released")
}

/// The tag a release record approved; `None` when it names none.
fn release_tag(record: &ReleaseRecordV07) -> Option<&str> {
    record
        .approved_inputs
        .as_ref()
        .and_then(|inputs| inputs.get("tag"))
        .and_then(Value::as_str)
}

/// The fields of a generation document row 0.7.4 carried over from the
/// 0.6 store, envelope and carried record together.
fn carried_over_row(row: &Enveloped<ImportedRecord<Value>>) -> Value {
    let record = &row.payload;
    json!({
        "origin": record.origin,
        "payload": record.payload,
        "payload_digest": record.payload_digest,
        "record_key": record.record_key,
        "recorded_at": row.recorded_at,
        "source_collection": record.source_collection,
        "status": row.status,
        "target": record.target,
        "urn": record.urn,
    })
}

/// Returns `row` with `field` set to `value`; `row` is an object.
fn with(mut row: Value, field: &str, value: Value) -> Value {
    if let Some(map) = row.as_object_mut() {
        map.insert(field.to_owned(), value);
    }
    row
}

/// The key kind of a collection whose keys can move.
fn kind_of(collection: &str) -> Option<AliasKind> {
    match collection {
        "milestone" => Some(AliasKind::Milestone),
        "batch" => Some(AliasKind::Batch),
        "task" => Some(AliasKind::Task),
        "plan_revision" => Some(AliasKind::Plan),
        _ => None,
    }
}

/// Whether `text` is a git commit or tree id: 40 lowercase hex digits.
fn is_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Collects each commit id and digest under `value`, with its dotted
/// field path below `field`.
fn hash_fields(value: &Value, field: String, found: &mut Vec<(String, String)>) {
    match value {
        Value::String(text) if is_commit(text) || text.starts_with("sha256:") => {
            found.push((field, text.clone()));
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                hash_fields(item, format!("{field}.{index}"), found);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                hash_fields(item, format!("{field}.{key}"), found);
            }
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

impl Rows {
    /// Every record the conversion appends to the `state` stream, in
    /// order: the alias rows, the entities, the Decisions, the memory
    /// notes and the legacy references; and the PlanRevision bodies the
    /// entities cite as blobs. Every row is scrubbed.
    fn records(
        &self,
        tree: &LegacyTree,
        names: &Names,
        aliases: &[ImportAlias],
    ) -> Result<(Vec<Body>, Vec<Vec<u8>>), ConvertError> {
        let mut records: Vec<Body> = aliases
            .iter()
            .map(|alias| Body::ImportAlias(alias.clone()))
            .collect();
        let mut entity = |collection: &str, key: String, mut row: Value| {
            scrub_value(&mut row);
            records.push(Body::LegacyEntity(LegacyEntity {
                collection: collection.to_owned(),
                key,
                row,
            }));
        };
        let batch_keys = |keys: &[String]| -> Value {
            keys.iter()
                .map(|key| names.get(AliasKind::Batch, key))
                .collect()
        };
        for (key, m) in &self.milestones {
            let converted = json!({"batches": batch_keys(&m.batches), "track": m.track});
            entity(
                "milestone",
                names.get(AliasKind::Milestone, key),
                with(m.row.clone(), CONVERTED, converted),
            );
        }
        for (key, b) in &self.batches {
            let milestone = b
                .milestone
                .as_deref()
                .map(|m| names.get(AliasKind::Milestone, m));
            let tasks: Value = b
                .tasks
                .iter()
                .map(|t| names.get(AliasKind::Task, t))
                .collect();
            let converted = json!({"milestone": milestone, "tasks": tasks});
            entity(
                "batch",
                names.get(AliasKind::Batch, key),
                with(b.row.clone(), CONVERTED, converted),
            );
        }
        for (key, t) in &self.tasks {
            let batch = t.batch.as_deref().map(|b| names.get(AliasKind::Batch, b));
            entity(
                "task",
                names.get(AliasKind::Task, key),
                with(t.row.clone(), CONVERTED, json!({"batch": batch})),
            );
        }
        let mut blobs = Vec::new();
        for (key, plan) in &self.plans {
            let mut body = plan.body.clone();
            scrub_value(&mut body);
            let bytes = serde_json::to_vec(&body)
                .map_err(|e| unconvertible(format!("plan_revision {key}"), e.to_string()))?;
            let blob = BlobRef {
                blob: parse_key(format!("sha256:{}", sha256_hex(&bytes)), || key.clone())?,
                bytes: bytes.len() as u64,
            };
            blobs.push(bytes);
            let stale = !CLOSED_PLAN.contains(&plan.status.as_str());
            let converted = json!({
                "status": if stale { "SUPERSEDED" } else { plan.status.as_str() },
                "reason": stale.then(|| format!("stale at import: {}", plan.status)),
                "parent": plan.parent.as_deref().map(|p| names.get(AliasKind::Plan, p)),
                "milestone": plan.milestone.as_deref().map(|m| names.get(AliasKind::Milestone, m)),
            });
            let row = with(
                with(plan.row.clone(), "body", json!(blob)),
                CONVERTED,
                converted,
            );
            entity("plan_revision", names.get(AliasKind::Plan, key), row);
        }
        for (key, track) in &tree.document.track {
            let row = json!({
                "campaign_refs": track.campaign_refs,
                "charter": track.charter,
                "created_at": track.created_at,
                "in_scope": track.in_scope,
                "key": track.key,
                "milestone_refs": track.milestone_refs,
                "origin": track.origin,
                "out_of_scope": track.out_of_scope,
                "owner": track.owner,
                "policy": track.policy,
                "revision": track.revision,
                "scope": track.scope,
                "status": track.status,
                "title": track.title,
                "uid": track.uid,
                "updated_at": track.updated_at,
                "urn": track.urn,
            });
            entity("track", key.clone(), row);
        }
        for (key, q) in &tree.document.open_question {
            let row = json!({
                "answer_refs": q.answer_refs,
                "blocking": q.blocking,
                "chosen_option_key": q.chosen_option_key,
                "created_at": q.created_at,
                "default_key": q.default_key,
                "drop_reason": q.drop_reason,
                "escalated_by_deadline": q.escalated_by_deadline,
                "key": q.key,
                "late_answers": q.late_answers,
                "options": q.options,
                "origin": q.origin,
                "override_until": q.override_until,
                "question": q.question,
                "rationale": q.rationale,
                "reply": q.reply,
                "resolution_actor": q.resolution_actor,
                "resolved_at": q.resolved_at,
                "revision": q.revision,
                "scope_ref": q.scope_ref,
                "status": q.status,
                "superseded_by_question_ref": q.superseded_by_question_ref,
                "uid": q.uid,
                "updated_at": q.updated_at,
                "urgency": q.urgency,
                "urn": q.urn,
            });
            entity("open_question", key.clone(), row);
        }
        for (key, a) in &tree.document.pending_action {
            let row = json!({
                "assignee_ref": a.assignee_ref,
                "bundle_digest": a.bundle_digest,
                "created_at": a.created_at,
                "default_on_timeout": a.default_on_timeout,
                "default_policy": a.default_policy,
                "dispositions": a.dispositions,
                "harness_attestation": a.harness_attestation,
                "id": a.id,
                "idempotency_key": a.idempotency_key,
                "kind": a.kind,
                "options": a.options,
                "override_until": a.override_until,
                "question": a.question,
                "receipt_ref": a.receipt_ref,
                "recommendation_rationale": a.recommendation_rationale,
                "recommended_option_id": a.recommended_option_id,
                "requested_by": a.requested_by,
                "resolution_actor": a.resolution_actor,
                "revision": a.revision,
                "selected_option_id": a.selected_option_id,
                "status": a.status,
                "subject_ref": a.subject_ref,
                "terms": a.terms,
                "updated_at": a.updated_at,
                "urn": a.urn,
            });
            entity("pending_action", key.clone(), row);
        }
        for (key, c) in &tree.document.campaign {
            let row = json!({
                "approved_plan_digest": c.approved_plan_digest,
                "artifact_revision_refs": c.artifact_revision_refs,
                "created_at": c.created_at,
                "evidence_budget": c.evidence_budget,
                "idempotency_key": c.idempotency_key,
                "key": c.key,
                "method_policy": c.method_policy,
                "origin": c.origin,
                "plan_revision": c.plan_revision,
                "plan_steps": c.plan_steps,
                "question_context": c.question_context,
                "revision": c.revision,
                "status": c.status,
                "stop": c.stop,
                "title": c.title,
                "track_ref": c.track_ref,
                "uid": c.uid,
                "updated_at": c.updated_at,
                "urn": c.urn,
            });
            entity("campaign", key.clone(), row);
        }
        for (key, policy) in &tree.document.sandbox_policy {
            entity("sandbox_policy", key.clone(), carried_over_row(policy));
        }
        for (key, outcome) in &tree.document.track_outcome {
            entity("track_outcome", key.clone(), carried_over_row(outcome));
        }
        if let Some(release) = last_release(tree) {
            let row = json!({
                "channel": release.channel,
                "key": release.key,
                "sha": release.source_sha,
                "tag": release_tag(release),
                "version": release.version,
            });
            entity("release", release.version.clone(), row);
        }
        for (key, d) in &self.decisions {
            let mut row = d.row.clone();
            scrub_value(&mut row);
            records.push(Body::LegacyDecision(LegacyDecisionRecord {
                key: names.get(AliasKind::Decision, key),
                status: d.status.clone(),
                row,
            }));
        }
        for row in tree.ledgers.memory.sources.iter().flat_map(|s| &s.rows) {
            let (key, mut note) = match &row.payload {
                MemoryPayload::Note(n) => (
                    n.id.clone(),
                    json!({
                        "body": n.body,
                        "confidence": n.confidence,
                        "created_at": n.created_at,
                        "expired_at": n.expired_at,
                        "id": n.id,
                        "payload_kind": n.payload_kind,
                        "promoted_to_artifact_id": n.promoted_to_artifact_id,
                        "review_due": n.review_due,
                        "scope_id": n.scope_id,
                        "source_ref": n.source_ref,
                        "status": n.status,
                        "summary": n.summary,
                        "tier": n.tier,
                        "title": n.title,
                    }),
                ),
                MemoryPayload::Legacy(store) => (
                    store.source_id.clone(),
                    json!({
                        "alias": store.alias,
                        "ledger": store.ledger,
                        "origin": store.origin,
                        "payload": store.payload,
                        "payload_digest": store.payload_digest,
                        "source_collection": store.source_collection,
                        "source_id": store.source_id,
                        "store_only": store.store_only,
                    }),
                ),
            };
            scrub_value(&mut note);
            records.push(Body::MemoryNote(MemoryNoteRecord { key, row: note }));
        }
        let mut seen = BTreeSet::new();
        for hashes in &self.hashes {
            let key = kind_of(hashes.collection)
                .map_or_else(|| hashes.key.clone(), |kind| names.get(kind, &hashes.key));
            let mut found = Vec::new();
            hash_fields(&hashes.value, hashes.field.to_owned(), &mut found);
            for (field, old) in found {
                if !seen.insert((hashes.collection, key.clone(), field.clone(), old.clone())) {
                    continue;
                }
                let new = match tree.rewrite_map.translate(&old) {
                    CommitRef::Rewritten { new, .. } => Some(new),
                    CommitRef::Legacy(_) => None,
                };
                records.push(Body::LegacyRef(LegacyRef {
                    collection: hashes.collection.to_owned(),
                    key: key.clone(),
                    field,
                    old,
                    new,
                }));
            }
        }
        Ok((records, blobs))
    }
}

/// Spells a legacy release version as a semantic version: a leading `v`
/// is dropped and a PEP 440 pre-release such as `0.7.0.dev1` or
/// `0.7.0rc2` becomes `0.7.0-dev.1` or `0.7.0-rc.2`.
fn legacy_version(version: &str) -> Option<Version> {
    let version = version.strip_prefix('v').unwrap_or(version);
    if let Ok(parsed) = version.parse() {
        return Some(parsed);
    }
    ["dev", "rc", "a", "b"].iter().find_map(|tag| {
        let (core, number) = version.split_once(tag)?;
        let core = core.strip_suffix('.').unwrap_or(core);
        format!("{core}-{tag}.{number}").parse().ok()
    })
}

/// The seal row of one Task: a COMPLETED Task met each criterion; any
/// other Task attempted none. A Task that is neither COMPLETED, DROPPED
/// nor CANCELLED was left out of the delivery, so it seals as DROPPED; a
/// Task the tree lists but holds no row for seals the same way.
fn seal_task(key: TaskKey, row: Option<&TaskRow>) -> SealTask {
    let status = match row.map(|row| row.status.as_str()) {
        Some("COMPLETED") => SealTaskStatus::Completed,
        Some("CANCELLED") => SealTaskStatus::Cancelled,
        _ => SealTaskStatus::Dropped,
    };
    let outcome = if status == SealTaskStatus::Completed {
        Outcome::Met
    } else {
        Outcome::NotAttempted
    };
    let criteria = (1..=row.map_or(0, |row| row.criteria))
        .filter_map(|n| format!("c{n}").parse::<CriterionKey>().ok())
        .map(|criterion| (criterion, outcome))
        .collect();
    SealTask {
        key,
        status,
        criteria,
    }
}

/// The new key of each moved legacy key; any other key keeps its name.
struct Names(BTreeMap<(AliasKind, String), String>);

impl Names {
    fn new(aliases: &[ImportAlias]) -> Self {
        Self(
            aliases
                .iter()
                .map(|alias| ((alias.kind, alias.old_key.clone()), alias.new_key.clone()))
                .collect(),
        )
    }

    fn get(&self, kind: AliasKind, key: &str) -> String {
        self.0
            .get(&(kind, key.to_owned()))
            .cloned()
            .unwrap_or_else(|| key.to_owned())
    }
}

/// Gives each key of `renumber` the next free key of its kind above every
/// key of `own` and `others`, in key order per kind.
fn allocate(
    renumber: &BTreeMap<AliasKind, BTreeSet<String>>,
    own: &BTreeMap<AliasKind, BTreeSet<String>>,
    others: &[BTreeMap<AliasKind, BTreeSet<String>>],
    code: &str,
) -> Result<Vec<ImportAlias>, ConvertError> {
    let mut aliases = Vec::new();
    for (&kind, keys) in renumber {
        let mut next = std::iter::once(own)
            .chain(others)
            .filter_map(|keys| keys.get(&kind))
            .flatten()
            .filter_map(|key| number(kind, key))
            .max()
            .unwrap_or(0);
        for old in keys {
            next += 1;
            let new = key_for(kind, next, code).ok_or_else(|| {
                unconvertible(
                    format!("{kind} {old}"),
                    "no free key is left above the inputs",
                )
            })?;
            aliases.push(ImportAlias {
                kind,
                old_key: old.clone(),
                new_key: new,
            });
        }
    }
    Ok(aliases)
}

/// The keys of the repository's own state at a merge: its seals, with
/// their Batches, Tasks and PlanRevisions, and its Decision rows.
fn existing_keys(tiers: &Tiers) -> BTreeMap<AliasKind, BTreeSet<String>> {
    let mut keys: BTreeMap<AliasKind, BTreeSet<String>> = KINDS
        .into_iter()
        .map(|kind| (kind, BTreeSet::new()))
        .collect();
    let mut add = |kind: AliasKind, key: &str| {
        if let Some(set) = keys.get_mut(&kind) {
            set.insert(key.to_owned());
        }
    };
    for seal in &tiers.seals {
        add(AliasKind::Milestone, seal.milestone.as_str());
        add(AliasKind::Plan, seal.plan.revision.as_str());
        seal.tasks
            .iter()
            .for_each(|task| add(AliasKind::Task, task.key.as_str()));
        for (batch, tasks) in seal.imported.iter().flat_map(|imported| &imported.batches) {
            add(AliasKind::Batch, batch.as_str());
            tasks
                .iter()
                .for_each(|task| add(AliasKind::Task, task.as_str()));
        }
    }
    for row in &tiers.decisions {
        add(AliasKind::Decision, row.key.as_str());
    }
    for record in &tiers.state {
        match &record.payload {
            Payload::Inline(Body::LegacyEntity(entity)) => {
                if let Some(kind) = kind_of(&entity.collection) {
                    add(kind, &entity.key);
                }
            }
            Payload::Inline(Body::LegacyDecision(decision)) => {
                add(AliasKind::Decision, &decision.key);
            }
            Payload::Inline(Body::ImportAlias(alias)) => add(alias.kind, &alias.new_key),
            Payload::Inline(_) | Payload::Blob { .. } => {}
        }
    }
    keys
}

/// The highest number per kind over every input, the moved keys included,
/// so a clone never reuses a key.
fn high(
    own: &BTreeMap<AliasKind, BTreeSet<String>>,
    others: &[BTreeMap<AliasKind, BTreeSet<String>>],
    aliases: &[ImportAlias],
    rows: &Rows,
) -> High {
    let top = |kind: AliasKind| {
        std::iter::once(own)
            .chain(others)
            .filter_map(|keys| keys.get(&kind))
            .flatten()
            .map(String::as_str)
            .chain(
                aliases
                    .iter()
                    .filter(|a| a.kind == kind)
                    .map(|a| a.new_key.as_str()),
            )
            .filter_map(|key| number(kind, key))
            .max()
            .unwrap_or(0)
    };
    High {
        milestone: top(AliasKind::Milestone),
        batch: top(AliasKind::Batch),
        task: top(AliasKind::Task),
        plan: top(AliasKind::Plan),
        decision: top(AliasKind::Decision),
        question: rows
            .questions
            .iter()
            .filter_map(|key| key.parse::<QuestionKey>().ok())
            .filter_map(|key| key.as_str()[4..].parse().ok())
            .max()
            .unwrap_or(0),
    }
}

const fn max_high(a: High, b: High) -> High {
    const fn max(a: u32, b: u32) -> u32 {
        if a > b { a } else { b }
    }
    High {
        milestone: max(a.milestone, b.milestone),
        batch: max(a.batch, b.batch),
        task: max(a.task, b.task),
        plan: max(a.plan, b.plan),
        decision: max(a.decision, b.decision),
        question: max(a.question, b.question),
    }
}

/// Spells a legacy RFC 3339 time as a UTC time to the second, dropping a
/// fraction and applying an offset: `2026-10-30T01:10:17.250744Z` and
/// `2026-10-30T03:10:17+02:00` both become `2026-10-30T01:10:17Z`. A time
/// with no zone is read as UTC.
fn utc_seconds(at: &str, subject: impl Fn() -> String) -> Result<UtcTimestamp, ConvertError> {
    let refuse = || unconvertible(subject(), format!("{at:?} is not an RFC 3339 UTC time"));
    let (local, zone) = at.split_at_checked(19).ok_or_else(refuse)?;
    let local: UtcTimestamp = format!("{local}Z").parse().map_err(|_| refuse())?;
    let zone = zone.strip_prefix('.').map_or(zone, |fraction| {
        fraction.trim_start_matches(|c: char| c.is_ascii_digit())
    });
    match zone_offset(zone).ok_or_else(refuse)? {
        0 => Ok(local),
        offset => shifted(&local, -offset).ok_or_else(refuse),
    }
}

/// The seconds an RFC 3339 zone is ahead of UTC: `Z`, `z` and no zone are
/// 0, `+HH:MM` and `-HH:MM` their signed value; `None` for anything else.
fn zone_offset(zone: &str) -> Option<i64> {
    if matches!(zone, "" | "Z" | "z") {
        return Some(0);
    }
    let sign = match zone.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let (hours, minutes) = zone.get(1..)?.split_once(':')?;
    let two_digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    if !two_digits(hours) || !two_digits(minutes) {
        return None;
    }
    let (hours, minutes): (i64, i64) = (hours.parse().ok()?, minutes.parse().ok()?);
    (hours < 24 && minutes < 60).then_some(sign * (hours * 3_600 + minutes * 60))
}

/// `at` moved by `delta` seconds; `None` before 1970 or past 9999.
fn shifted(at: &UtcTimestamp, delta: i64) -> Option<UtcTimestamp> {
    let text = at.as_str();
    let field = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let days = eawf_layout::civil::days_from_civil(field(0, 4)?, field(5, 7)?, field(8, 10)?);
    let seconds = days * 86_400 + field(11, 13)? * 3_600 + field(14, 16)? * 60 + field(17, 19)?;
    utc_from_unix(u64::try_from(seconds + delta).ok()?).ok()
}

fn parse_key<K>(key: String, subject: impl Fn() -> String) -> Result<K, ConvertError>
where
    K: TryFrom<String>,
    K::Error: fmt::Display,
{
    K::try_from(key).map_err(|error| unconvertible(subject(), error.to_string()))
}

fn unconvertible(subject: String, reason: impl Into<String>) -> ConvertError {
    ConvertError::Unconvertible {
        subject,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ConvertError, utc_seconds};

    fn utc(at: &str) -> Result<String, ConvertError> {
        utc_seconds(at, || "subject".to_owned()).map(|at| at.as_str().to_owned())
    }

    #[test]
    fn utc_seconds_drops_the_fraction_of_a_utc_time() {
        assert_eq!(
            utc("2026-10-30T01:10:17.250744Z").unwrap(),
            "2026-10-30T01:10:17Z"
        );
        assert_eq!(utc("2026-10-30T01:10:17Z").unwrap(), "2026-10-30T01:10:17Z");
    }

    #[test]
    fn utc_seconds_applies_a_positive_offset() {
        assert_eq!(
            utc("2026-10-30T03:10:17.25+02:00").unwrap(),
            "2026-10-30T01:10:17Z"
        );
        assert_eq!(
            utc("2026-01-01T01:30:00+02:00").unwrap(),
            "2025-12-31T23:30:00Z"
        );
    }

    #[test]
    fn utc_seconds_applies_a_negative_or_zero_offset() {
        assert_eq!(
            utc("2028-02-28T23:15:00-01:00").unwrap(),
            "2028-02-29T00:15:00Z"
        );
        assert_eq!(
            utc("2026-10-30T01:10:17+00:00").unwrap(),
            "2026-10-30T01:10:17Z"
        );
    }

    #[test]
    fn utc_seconds_refuses_a_malformed_time_or_offset() {
        for at in [
            "",
            "2026-10-30",
            "2026-10-30T01:10:17+2:00",
            "2026-10-30T01:10:17+24:00",
            "2026-10-30T01:10:17 UTC",
        ] {
            assert!(
                matches!(utc(at), Err(ConvertError::Unconvertible { .. })),
                "{at:?}"
            );
        }
    }
}
