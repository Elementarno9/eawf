//! The in-memory entity index of one repository: every `state` record that
//! recovery replays and every record the writer commits after it,
//! projected by kind, beside the seals and Decision rows of the committed
//! tier. Reads are answered from here, never from the log.
//!
//! The index is a pure projection: [`Index::apply`] takes records in log
//! order and does no input or output, so recovery and the writer feed it
//! the same way and a replay rebuilds the same index.

use std::collections::BTreeMap;

use eawf_model::decision::DecisionRow;
use eawf_model::domain::Receipt;
use eawf_model::keys::{Digest, MilestoneKey};
use eawf_model::seal::Seal;
use eawf_model::status::{
    EntityRef, EntityStatus, Lifecycle, MilestoneStatus, PlanRevisionStatus, RunStatus, TaskStatus,
};
use eawf_store::record::{
    AliasKind, Body, CriterionEvidence, EntityEdit, EntityRow, Kind, LegacyDecisionRecord,
    LegacyRef, MilestoneSealed, Notice, Payload, QuestionSetOpened, Record, RequestStamp,
    StatusMove, StreamName,
};

use serde_json::Value;

/// The legacy collection whose rows are Tasks.
const TASK_COLLECTION: &str = "task";

/// The legacy collection whose rows are Milestones.
const MILESTONE_COLLECTION: &str = "milestone";

/// The legacy collection whose rows are PlanRevisions.
const PLAN_COLLECTION: &str = "plan_revision";

/// The field of a legacy row holding its effective status.
const STATUS_FIELD: &str = "status";

/// The field of a legacy row holding its 0.7.4 revision.
const REVISION_FIELD: &str = "revision";

/// The field of a legacy row holding the references the importer
/// converted, such as a Milestone's `track`.
const CONVERTED_FIELD: &str = "converted";

/// The kind of an entity whose revision the index counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntityKind {
    /// A Track.
    Track,
    /// A Milestone.
    Milestone,
    /// A Batch.
    Batch,
    /// A Task.
    Task,
    /// A Run.
    Run,
    /// A PlanRevision.
    PlanRevision,
}

impl EntityKind {
    /// Returns the kind and key `entity` names.
    #[must_use]
    pub fn of(entity: &EntityRef) -> (Self, String) {
        match entity {
            EntityRef::Track(key) => (Self::Track, key.to_string()),
            EntityRef::Milestone(key) => (Self::Milestone, key.to_string()),
            EntityRef::Batch(key) => (Self::Batch, key.to_string()),
            EntityRef::Task(key) => (Self::Task, key.to_string()),
            EntityRef::Run(key) => (Self::Run, key.to_string()),
        }
    }

    /// Returns the kind whose rows a legacy collection holds, if any.
    fn of_collection(collection: &str) -> Option<Self> {
        match collection {
            "track" => Some(Self::Track),
            MILESTONE_COLLECTION => Some(Self::Milestone),
            "batch" => Some(Self::Batch),
            TASK_COLLECTION => Some(Self::Task),
            PLAN_COLLECTION => Some(Self::PlanRevision),
            _ => None,
        }
    }

    /// Returns the legacy collection of this kind; Runs have none.
    const fn collection(self) -> Option<&'static str> {
        match self {
            Self::Track => Some("track"),
            Self::Milestone => Some(MILESTONE_COLLECTION),
            Self::Batch => Some("batch"),
            Self::Task => Some(TASK_COLLECTION),
            Self::PlanRevision => Some(PLAN_COLLECTION),
            Self::Run => None,
        }
    }
}

/// The current status of an entity as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentStatus {
    /// A status of the entity's closed set.
    Known(EntityStatus),
    /// A legacy row's status the current model lacks, as written.
    Legacy(String),
}

/// Proof that an index holds its repository's whole `run` stream, which
/// every accessor that answers from Run records takes, so no caller can
/// read Runs from an index whose stream still waits on disk. Only
/// [`Index::runs_loaded`] makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunsLoaded(());

/// The projection of one repository's records.
#[derive(Debug, Default)]
pub struct Index {
    /// Whether the `run` stream is left on disk until its first use, as
    /// recovery leaves it; while it is, `run` records are not applied.
    runs_deferred: bool,
    /// The `seq` the next `run` record must reach to be applied; a lower
    /// one was applied by the load already.
    run_next: u64,
    /// The `seq` of the last `state` record applied.
    last_seq: Option<u64>,
    /// The records applied per kind, by wire name.
    counts: BTreeMap<&'static str, u64>,
    /// Each moved legacy key under its kind and old key.
    aliases: BTreeMap<(AliasKind, String), String>,
    /// Each legacy entity row under its collection, then its key.
    entities: BTreeMap<String, BTreeMap<String, Value>>,
    /// Each legacy Decision in full under its key.
    legacy_decisions: BTreeMap<String, LegacyDecisionRecord>,
    /// The legacy commit ids and digests under the collection and key of
    /// the row that held them.
    refs: BTreeMap<(String, String), Vec<LegacyRef>>,
    /// Each legacy memory entry under its id.
    memory: BTreeMap<String, Value>,
    /// The last status each Task moved to through a `task.status` record.
    task_status: BTreeMap<String, TaskStatus>,
    /// The last status of each Run this index saw a `run.status` for.
    run_status: BTreeMap<String, RunStatus>,
    /// The evidence files each Task's criteria cite, under the Task key.
    evidence: BTreeMap<String, Vec<CriterionEvidence>>,
    /// The `milestone.sealed` record of each sealed Milestone.
    sealed: BTreeMap<String, MilestoneSealed>,
    /// Each committed seal under its Milestone key.
    seals: BTreeMap<String, Seal>,
    /// Each committed Decision row under its key.
    decisions: BTreeMap<String, DecisionRow>,
    /// The revision of every entity a record named: its 0.7.4 revision
    /// or 1 when imported, 1 when created, one more for each change.
    revisions: BTreeMap<(EntityKind, String), u64>,
    /// The status of every entity a create or a move named, last first
    /// over the legacy row's.
    statuses: BTreeMap<(EntityKind, String), EntityStatus>,
    /// The row of every entity a create admitted, its edits applied; its
    /// status stays the created one, `statuses` holds the current.
    rows: BTreeMap<(EntityKind, String), EntityRow>,
    /// The Milestone and status of each submitted PlanRevision.
    plans: BTreeMap<String, (String, PlanRevisionStatus)>,
    /// How many `evidence.recorded` records were applied.
    evidence_rows: u64,
    /// The digest of each committed request and its receipt, under its
    /// idempotency key.
    answered: BTreeMap<String, (Digest, Receipt)>,
    /// Each question set the hub opened under its key.
    question_sets: BTreeMap<String, QuestionSetOpened>,
    /// Each notice not cleared under its key, the last filed.
    notices: BTreeMap<String, Notice>,
}

impl Index {
    /// Projects one record, given in log order: a later record of the same
    /// entity replaces the earlier one. The index keeps the record's body
    /// rather than a copy of it.
    pub fn apply(&mut self, record: Record) {
        let kind = record.payload.kind();
        let stream = match &record.payload {
            Payload::Inline(Body::SegmentOpen(open)) => Some(open.stream),
            Payload::Inline(_) | Payload::Blob { .. } => kind.stream(),
        };
        match stream {
            Some(StreamName::State) => self.last_seq = Some(record.seq),
            Some(StreamName::Run) => {
                // A deferred stream is still on disk, and a record below
                // `run_next` came in with the load.
                if self.runs_deferred || record.seq < self.run_next {
                    return;
                }
                self.run_next = record.seq + 1;
            }
            None => {}
        }
        *self.counts.entry(kind.as_str()).or_default() += 1;
        let Record {
            seq, at, payload, ..
        } = record;
        let at = at.as_str();
        // A body over the inline cap sits in the blob store; the index
        // counts it and leaves it to a reader that needs it.
        let Payload::Inline(body) = payload else {
            return;
        };
        match body {
            // Headers carry no entity; their `seq` is taken above.
            Body::SegmentOpen(_) => {}
            Body::MilestoneSealed(sealed) => {
                self.sealed
                    .insert(sealed.milestone.as_str().to_owned(), sealed);
            }
            Body::CriterionEvidence(evidence) => {
                self.evidence
                    .entry(evidence.task.as_str().to_owned())
                    .or_default()
                    .push(evidence);
            }
            Body::TaskStatus(set) => {
                let key = set.task.to_string();
                let status = EntityStatus::Task(set.status);
                self.status_set(seq, at, set.request.as_ref(), EntityKind::Task, key, status);
            }
            Body::RunStatus(set) => {
                let key = set.run.to_string();
                let status = EntityStatus::Run(set.status);
                self.status_set(seq, at, set.request.as_ref(), EntityKind::Run, key, status);
            }
            Body::EntityCreated(created) => self.created(seq, at, &created.request, created.entity),
            Body::EntityEdited(edited) => self.edited(seq, at, &edited.request, &edited.edit),
            Body::EntityStatus(set) => self.moved(seq, at, &set.request, &set.entity),
            Body::PlanSubmitted(plan) => {
                let key = plan.proposal.key.to_string();
                let milestone = plan.proposal.body.milestone.key.to_string();
                let (before, after) = self.bump(EntityKind::PlanRevision, &key, 1);
                self.plans.insert(key.clone(), (milestone, plan.status));
                self.answer(seq, at, &plan.request, key, before, Some(after));
            }
            Body::RecordAppended(appended) => {
                let entity_ref = format!("{}@{seq}", appended.kind.as_str());
                self.answer(seq, at, &appended.request, entity_ref, None, None);
            }
            Body::EvidenceRecorded(evidence) => {
                self.evidence_rows += 1;
                let entity_ref = format!("EVD-{:04}", self.evidence_rows);
                self.answer(seq, at, &evidence.request, entity_ref, None, None);
            }
            Body::ImportAlias(alias) => {
                self.aliases
                    .insert((alias.kind, alias.old_key), alias.new_key);
            }
            Body::LegacyEntity(mut entity) => {
                shrink(&mut entity.row);
                if let Some(kind) = EntityKind::of_collection(&entity.collection) {
                    self.bump(kind, &entity.key, legacy_revision(&entity.row));
                }
                self.entities
                    .entry(entity.collection)
                    .or_default()
                    .insert(entity.key, entity.row);
            }
            Body::LegacyDecision(decision) => {
                self.legacy_decisions.insert(decision.key.clone(), decision);
            }
            Body::LegacyRef(legacy) => {
                self.refs
                    .entry((legacy.collection.clone(), legacy.key.clone()))
                    .or_default()
                    .push(legacy);
            }
            Body::MemoryNote(mut note) => {
                shrink(&mut note.row);
                self.memory.insert(note.key, note.row);
            }
            Body::QuestionSet(opened) => {
                let key = opened.set.key.to_string();
                let revision = u64::from(opened.set.revision.get());
                self.answer(seq, at, &opened.request, key.clone(), None, Some(revision));
                self.question_sets.insert(key, *opened);
            }
            Body::Notice(notice) => {
                if notice.cleared {
                    self.notices.remove(&notice.key);
                } else {
                    self.notices.insert(notice.key.clone(), notice);
                }
            }
            // Runtime and jail records project into no entity this index
            // serves; they are counted above.
            Body::RunOpen(_)
            | Body::RunLaunch(_)
            | Body::RunPhase(_)
            | Body::RunSession(_)
            | Body::RunCheckpoint(_)
            | Body::RunReport(_)
            | Body::BatchStep(_)
            | Body::LoginPaused(_)
            | Body::Usage(_)
            | Body::RateLimit(_)
            | Body::RunStall(_)
            | Body::BudgetCrossing(_)
            | Body::RunError(_)
            | Body::CommitIntent(_)
            | Body::CommitDone(_)
            | Body::SandboxDecision(_)
            | Body::JailPcCheck(_) => {}
        }
    }

    /// Moves the revision of the entity `key` of `kind` one up, to at least
    /// `base`, and returns it before, `None` for an entity no record named
    /// yet, and after.
    fn bump(&mut self, kind: EntityKind, key: &str, base: u64) -> (Option<u64>, u64) {
        let slot = (kind, key.to_owned());
        let before = self.revisions.get(&slot).copied();
        let after = before.map_or(1, |revision| revision + 1).max(base);
        self.revisions.insert(slot, after);
        (before, after)
    }

    /// Records the current status of an entity, in the Task and Run
    /// tallies too.
    fn set_status(&mut self, kind: EntityKind, key: String, status: EntityStatus) {
        match status {
            EntityStatus::Task(task) => {
                self.task_status.insert(key.clone(), task);
            }
            EntityStatus::Run(run) => {
                self.run_status.insert(key.clone(), run);
            }
            EntityStatus::Track(_) | EntityStatus::Milestone(_) | EntityStatus::Batch(_) => {}
        }
        self.statuses.insert((kind, key), status);
    }

    /// Files the receipt of the mutation the record of `seq`, written at
    /// `at`, answers under its request's idempotency key.
    fn answer(
        &mut self,
        seq: u64,
        at: &str,
        request: &RequestStamp,
        entity_ref: String,
        revision_before: Option<u64>,
        revision_after: Option<u64>,
    ) {
        let receipt = Receipt {
            operation: request.operation.clone(),
            entity_ref,
            revision_before,
            revision_after,
            seq,
            at: at.to_owned(),
            idempotency_key: request.idempotency_key.clone(),
        };
        self.answered.insert(
            request.idempotency_key.clone(),
            (request.digest.clone(), receipt),
        );
    }

    fn created(&mut self, seq: u64, at: &str, request: &RequestStamp, row: EntityRow) {
        let (kind, key, status) = match &row {
            EntityRow::Track(row) => (
                EntityKind::Track,
                row.key.to_string(),
                EntityStatus::Track(row.status),
            ),
            EntityRow::Milestone(row) => (
                EntityKind::Milestone,
                row.key.to_string(),
                EntityStatus::Milestone(row.status.into()),
            ),
            EntityRow::Batch(row) => (
                EntityKind::Batch,
                row.key.to_string(),
                EntityStatus::Batch(row.status),
            ),
            EntityRow::Task(row) => (
                EntityKind::Task,
                row.key.to_string(),
                EntityStatus::Task(row.status),
            ),
            EntityRow::Run(row) => (
                EntityKind::Run,
                row.key.to_string(),
                EntityStatus::Run(row.status),
            ),
        };
        let (before, after) = self.bump(kind, &key, 1);
        self.set_status(kind, key.clone(), status);
        self.rows.insert((kind, key.clone()), row);
        self.answer(seq, at, request, key, before, Some(after));
    }

    /// Applies an edit to the created row, or to the legacy row of an
    /// imported entity, whose 0.7.4 Track calls its name `title`.
    fn edited(&mut self, seq: u64, at: &str, request: &RequestStamp, edit: &EntityEdit) {
        let (kind, key, fields) = match edit {
            EntityEdit::Milestone(set) => (
                EntityKind::Milestone,
                set.key.to_string(),
                [("title", &set.title), ("description", &set.description)]
                    .into_iter()
                    .filter_map(|(field, value)| Some((field, value.clone()?)))
                    .collect::<Vec<_>>(),
            ),
            EntityEdit::Track(set) => (
                EntityKind::Track,
                set.key.to_string(),
                vec![("title", set.name.clone())],
            ),
        };
        match (edit, self.rows.get_mut(&(kind, key.clone()))) {
            (EntityEdit::Milestone(set), Some(EntityRow::Milestone(row))) => {
                if let Some(title) = &set.title {
                    row.title.clone_from(title);
                }
                if let Some(description) = &set.description {
                    row.description.clone_from(description);
                }
            }
            (EntityEdit::Track(set), Some(EntityRow::Track(row))) => row.name.clone_from(&set.name),
            _ => {
                let legacy = kind
                    .collection()
                    .and_then(|collection| self.entities.get_mut(collection))
                    .and_then(|rows| rows.get_mut(&key))
                    .and_then(Value::as_object_mut);
                if let Some(row) = legacy {
                    for (field, value) in fields {
                        row.insert(field.to_owned(), Value::String(value));
                    }
                }
            }
        }
        let (before, after) = self.bump(kind, &key, 0);
        self.answer(seq, at, request, key, before, Some(after));
    }

    fn moved(&mut self, seq: u64, at: &str, request: &RequestStamp, status_move: &StatusMove) {
        let (kind, key, status) = match status_move {
            StatusMove::Track(moved) => (
                EntityKind::Track,
                moved.key.to_string(),
                EntityStatus::Track(moved.to),
            ),
            StatusMove::Milestone(moved) => (
                EntityKind::Milestone,
                moved.key.to_string(),
                EntityStatus::Milestone(moved.to.into()),
            ),
            StatusMove::Batch(moved) => (
                EntityKind::Batch,
                moved.key.to_string(),
                EntityStatus::Batch(moved.to),
            ),
        };
        self.status_set(seq, at, Some(request), kind, key, status);
    }

    /// Moves an entity to `status`, one revision up, and files the receipt
    /// of the request that moved it, when a request did.
    fn status_set(
        &mut self,
        seq: u64,
        at: &str,
        request: Option<&RequestStamp>,
        kind: EntityKind,
        key: String,
        status: EntityStatus,
    ) {
        let (before, after) = self.bump(kind, &key, 0);
        self.set_status(kind, key.clone(), status);
        if let Some(request) = request {
            self.answer(seq, at, request, key, before, Some(after));
        }
    }

    /// Returns the revision of the entity `key` of `kind`: its 0.7.4
    /// revision or 1 when imported, 1 when created, and one more for each
    /// edit or move since. `None` when no record names it, so it does not
    /// exist. `_runs` proves the moves of a Run are counted.
    #[must_use]
    pub fn revision(&self, kind: EntityKind, key: &str, _runs: RunsLoaded) -> Option<u64> {
        self.revisions.get(&(kind, key.to_owned())).copied()
    }

    /// Returns the current status of `entity`: the last create or move,
    /// else the status of its legacy row. `None` for an entity no record
    /// names and for a legacy row without a status. `_runs` proves the
    /// moves of a Run are applied.
    #[must_use]
    pub fn status(&self, entity: &EntityRef, _runs: RunsLoaded) -> Option<CurrentStatus> {
        self.current_status(entity)
    }

    /// [`Index::status`] for the kinds outside the `run` stream.
    fn current_status(&self, entity: &EntityRef) -> Option<CurrentStatus> {
        let (kind, key) = EntityKind::of(entity);
        if let Some(status) = self.statuses.get(&(kind, key.clone())) {
            return Some(CurrentStatus::Known(*status));
        }
        let raw = self
            .entity(kind.collection()?, &key)?
            .get(STATUS_FIELD)?
            .as_str()?;
        Some(parse_status(kind, raw))
    }

    /// Returns every Milestone of the Track `track` with its status, in key
    /// order; a legacy Milestone whose key or status the current model
    /// lacks is left out, as no guard reads it.
    #[must_use]
    pub fn track_milestones(&self, track: &str) -> Vec<(MilestoneKey, MilestoneStatus)> {
        let created = self.rows.values().filter_map(|row| match row {
            EntityRow::Milestone(row) if row.track.as_str() == track => Some(row.key.to_string()),
            EntityRow::Milestone(_)
            | EntityRow::Track(_)
            | EntityRow::Batch(_)
            | EntityRow::Task(_)
            | EntityRow::Run(_) => None,
        });
        let imported = self
            .entities(MILESTONE_COLLECTION)
            .filter(|(_, row)| converted(row, "track") == Some(track))
            .map(|(key, _)| key.to_owned());
        let mut milestones: Vec<(MilestoneKey, MilestoneStatus)> = created
            .chain(imported)
            .filter_map(|key| {
                let key: MilestoneKey = key.parse().ok()?;
                match self.current_status(&EntityRef::Milestone(key.clone()))? {
                    CurrentStatus::Known(EntityStatus::Milestone(status)) => Some((key, status)),
                    CurrentStatus::Known(_) | CurrentStatus::Legacy(_) => None,
                }
            })
            .collect();
        milestones.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        milestones
    }

    /// Returns the status of the PlanRevision of the Milestone `milestone`:
    /// APPLIED when one of its revisions is, else the status of its
    /// highest key; `None` when it has none. An imported revision whose
    /// status the current model lacks counts as none.
    #[must_use]
    pub fn milestone_plan(&self, milestone: &str) -> Option<PlanRevisionStatus> {
        let submitted = self
            .plans
            .iter()
            .filter(|(_, (of, _))| of == milestone)
            .map(|(key, (_, status))| (key.as_str(), Some(*status)));
        let imported = self
            .entities(PLAN_COLLECTION)
            .filter(|(_, row)| converted(row, "milestone") == Some(milestone))
            .map(|(key, row)| {
                let status = converted(row, STATUS_FIELD)
                    .and_then(|raw| serde_json::from_value(Value::String(raw.to_owned())).ok());
                (key, status)
            });
        let mut revisions: Vec<(&str, Option<PlanRevisionStatus>)> =
            submitted.chain(imported).collect();
        if revisions
            .iter()
            .any(|(_, status)| *status == Some(PlanRevisionStatus::Applied))
        {
            return Some(PlanRevisionStatus::Applied);
        }
        revisions.sort_by_key(|(key, _)| *key);
        revisions.last().and_then(|(_, status)| *status)
    }

    /// Returns the request digest and the receipt of the mutation committed
    /// under `idempotency_key`; `None` when none was. `_runs` proves the
    /// receipts of Run moves are held.
    #[must_use]
    pub fn answered(
        &self,
        idempotency_key: &str,
        _runs: RunsLoaded,
    ) -> Option<(&Digest, &Receipt)> {
        self.answered
            .get(idempotency_key)
            .map(|(digest, receipt)| (digest, receipt))
    }

    /// Returns each question set the hub opened, under its key.
    #[must_use]
    pub const fn question_sets(&self) -> &BTreeMap<String, QuestionSetOpened> {
        &self.question_sets
    }

    /// Returns each notice not cleared, under its key, as last filed.
    /// `_runs` proves the `run` stream that holds them is applied.
    #[must_use]
    pub const fn notices(&self, _runs: RunsLoaded) -> &BTreeMap<String, Notice> {
        &self.notices
    }

    /// Leaves the `run` stream on disk: `run` records are not applied until
    /// [`Index::load_runs`] takes the stream. Recovery defers it, so it
    /// reads no `run` segment in full.
    pub fn defer_runs(&mut self) {
        self.runs_deferred = true;
    }

    /// Returns the proof that the index holds its whole `run` stream;
    /// `None` while the stream waits on disk for its first use.
    #[must_use]
    pub const fn runs_loaded(&self) -> Option<RunsLoaded> {
        if self.runs_deferred {
            None
        } else {
            Some(RunsLoaded(()))
        }
    }

    /// Takes the whole `run` stream, `records` in log order, and applies
    /// every `run` record from then on. A record the writer applies later
    /// that the load already held is not applied twice.
    ///
    /// Returns the proof the Run accessors take.
    pub fn load_runs(&mut self, records: Vec<Record>) -> RunsLoaded {
        self.runs_deferred = false;
        for record in records {
            self.apply(record);
        }
        RunsLoaded(())
    }

    /// Takes the committed tier: every seal and every Decision row, which
    /// replace any loaded before.
    pub fn load_committed(&mut self, seals: Vec<Seal>, decisions: Vec<DecisionRow>) {
        self.seals = seals
            .into_iter()
            .map(|seal| (seal.milestone.as_str().to_owned(), seal))
            .collect();
        self.decisions = decisions
            .into_iter()
            .map(|row| (row.key.as_str().to_owned(), row))
            .collect();
    }

    /// Returns the `seq` of the last `state` record applied; `None` while
    /// the stream has none.
    #[must_use]
    pub const fn last_seq(&self) -> Option<u64> {
        self.last_seq
    }

    /// Returns how many records of `kind` were applied.
    #[must_use]
    pub fn count(&self, kind: Kind) -> u64 {
        self.counts.get(kind.as_str()).copied().unwrap_or(0)
    }

    /// Returns the legacy row of `key` in `collection`, such as `task` or
    /// `open_question`, as the importer wrote it: its fields, its effective
    /// `status` and its `converted` references. `key` is the key after any
    /// alias; [`Index::alias`] resolves an old one.
    #[must_use]
    pub fn entity(&self, collection: &str, key: &str) -> Option<&Value> {
        self.entities.get(collection)?.get(key)
    }

    /// Returns the rows created through the hub, in kind and key order; an
    /// imported entity has none.
    pub fn created_rows(&self) -> impl Iterator<Item = &EntityRow> {
        self.rows.values()
    }

    /// Returns the status the last create or move set on `key` of `kind`,
    /// as the wire spells it; `None` for an entity no create or move named,
    /// whose status is its legacy row's.
    #[must_use]
    pub fn moved_status(&self, kind: EntityKind, key: &str) -> Option<&'static str> {
        Some(match self.statuses.get(&(kind, key.to_owned()))? {
            EntityStatus::Track(status) => status.as_str(),
            EntityStatus::Milestone(status) => status.as_str(),
            EntityStatus::Batch(status) => status.as_str(),
            EntityStatus::Task(status) => status.as_str(),
            EntityStatus::Run(status) => status.as_str(),
        })
    }

    /// Returns every legacy row of `collection` with its key, in key order;
    /// none for a collection the index holds no row of.
    pub fn entities(&self, collection: &str) -> impl Iterator<Item = (&str, &Value)> {
        self.entities
            .get(collection)
            .into_iter()
            .flat_map(|rows| rows.iter().map(|(key, row)| (key.as_str(), row)))
    }

    /// Returns the key the importer moved `old_key` of `kind` to; `None`
    /// for a key that did not move.
    #[must_use]
    pub fn alias(&self, kind: AliasKind, old_key: &str) -> Option<&str> {
        self.aliases
            .get(&(kind, old_key.to_owned()))
            .map(String::as_str)
    }

    /// Returns the committed seal of the Milestone `key`.
    #[must_use]
    pub fn seal(&self, key: &str) -> Option<&Seal> {
        self.seals.get(key)
    }

    /// Returns every committed seal, in Milestone key order.
    pub fn seals(&self) -> impl Iterator<Item = &Seal> {
        self.seals.values()
    }

    /// Returns every committed Decision row, in key order.
    pub fn decisions(&self) -> impl Iterator<Item = &DecisionRow> {
        self.decisions.values()
    }

    /// Returns the legacy Decision `key` in full, the rationale included.
    #[must_use]
    pub fn legacy_decision(&self, key: &str) -> Option<&LegacyDecisionRecord> {
        self.legacy_decisions.get(key)
    }

    /// Returns the legacy commit ids and digests the row `key` of
    /// `collection` held, in log order.
    #[must_use]
    pub fn refs(&self, collection: &str, key: &str) -> &[LegacyRef] {
        self.refs
            .get(&(collection.to_owned(), key.to_owned()))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the legacy memory entry `key`.
    #[must_use]
    pub fn memory_note(&self, key: &str) -> Option<&Value> {
        self.memory.get(key)
    }

    /// Returns the evidence files the criteria of the Task `key` cite, in
    /// log order.
    #[must_use]
    pub fn evidence(&self, key: &str) -> &[CriterionEvidence] {
        self.evidence.get(key).map_or(&[], Vec::as_slice)
    }

    /// Returns the `milestone.sealed` record of the Milestone `key`.
    #[must_use]
    pub fn sealed(&self, key: &str) -> Option<&MilestoneSealed> {
        self.sealed.get(key)
    }

    /// Returns every Task with its effective status, in key order: the
    /// last `task.status` record, else the legacy row's `status`. A legacy
    /// status the current model lacks reads as written.
    pub fn tasks(&self) -> impl Iterator<Item = (&str, &str)> {
        let legacy = self.entities(TASK_COLLECTION).map(|(key, row)| {
            let status = self.task_status.get(key).map_or_else(
                || row.get(STATUS_FIELD).and_then(Value::as_str).unwrap_or(""),
                |status| status.as_str(),
            );
            (key, status)
        });
        let rows = self.entities.get(TASK_COLLECTION);
        let moved_only = self
            .task_status
            .iter()
            .filter(move |(key, _)| rows.is_none_or(|rows| !rows.contains_key(*key)))
            .map(|(key, status)| (key.as_str(), status.as_str()));
        legacy.chain(moved_only)
    }

    /// Returns how many Runs have a last status that is not terminal.
    #[must_use]
    pub fn runs_live(&self, _runs: RunsLoaded) -> usize {
        self.run_status
            .values()
            .filter(|status| !is_terminal(**status))
            .count()
    }

    /// Returns every Run a create or a `run.status` named, with its last
    /// status, in key order.
    pub fn runs(&self, _runs: RunsLoaded) -> impl Iterator<Item = (&str, RunStatus)> {
        self.run_status
            .iter()
            .map(|(key, status)| (key.as_str(), *status))
    }
}

/// Drops the spare capacity of every array and string in `value`. A parsed
/// array keeps the room it grew into while it was read, and the index
/// keeps its rows for the life of the hub.
fn shrink(value: &mut Value) {
    match value {
        Value::Array(items) => {
            items.shrink_to_fit();
            items.iter_mut().for_each(shrink);
        }
        Value::Object(fields) => fields.values_mut().for_each(shrink),
        Value::String(text) => text.shrink_to_fit(),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Returns the revision an imported row starts at: its own positive one,
/// on the row or on the `record` it nests when it carries no `urn`, else
/// one plus each continuation move it made, as the entity reads count it.
fn legacy_revision(row: &Value) -> u64 {
    let fields = match row.get("record") {
        Some(record @ Value::Object(_)) if row.get("urn").is_none() => record,
        _ => row,
    };
    fields
        .get(REVISION_FIELD)
        .and_then(Value::as_u64)
        .filter(|revision| *revision > 0)
        .unwrap_or_else(|| {
            1 + row
                .get("continuation")
                .and_then(Value::as_array)
                .map_or(0, |moves| moves.len() as u64)
        })
}

/// Returns the reference `field` the importer converted on a legacy row.
fn converted<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(CONVERTED_FIELD)?.get(field)?.as_str()
}

/// Reads a legacy row's status `raw` in the closed set of `kind`.
fn parse_status(kind: EntityKind, raw: &str) -> CurrentStatus {
    let value = Value::String(raw.to_owned());
    let known = match kind {
        EntityKind::Track => serde_json::from_value(value).map(EntityStatus::Track),
        EntityKind::Milestone => serde_json::from_value(value).map(EntityStatus::Milestone),
        EntityKind::Batch => serde_json::from_value(value).map(EntityStatus::Batch),
        EntityKind::Task => serde_json::from_value(value).map(EntityStatus::Task),
        EntityKind::Run | EntityKind::PlanRevision => {
            return CurrentStatus::Legacy(raw.to_owned());
        }
    };
    known.map_or_else(
        |_| CurrentStatus::Legacy(raw.to_owned()),
        CurrentStatus::Known,
    )
}

/// Returns whether no lifecycle edge leaves `status`.
pub fn is_terminal<S: Lifecycle>(status: S) -> bool {
    S::ALL.iter().all(|to| !status.has_edge(*to))
}

#[cfg(test)]
mod tests {
    use eawf_model::rows::TaskRow;
    use eawf_model::status::{
        EntityRef, EntityStatus, MilestoneStatus, PlanRevisionStatus, TaskStatus,
    };
    use eawf_store::record::{
        Body, EntityCreated, EntityRow, EntityStatusSet, LegacyEntity, Moved, Payload, Record,
        RequestStamp, StatusMove, TaskStatusSet, UtcMillis,
    };
    use serde_json::{Value, json};

    use super::{CurrentStatus, EntityKind, Index, RunsLoaded};

    /// The index of these tests defers no stream.
    const RUNS: RunsLoaded = RunsLoaded(());

    fn record(seq: u64, body: Body) -> Record {
        Record {
            seq,
            prev: None,
            at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned()).unwrap(),
            actor: "hub".to_owned(),
            repo: "ABC".parse().unwrap(),
            payload: Payload::Inline(body),
        }
    }

    fn legacy(collection: &str, key: &str, row: Value) -> Body {
        Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row,
        })
    }

    fn stamp(key: &str) -> RequestStamp {
        RequestStamp::new("op", key, &json!({"key": key})).unwrap()
    }

    #[test]
    fn index_revisions_start_at_the_legacy_revision_and_count_each_change() {
        let mut index = Index::default();
        let task: EntityRef = EntityRef::Task("ABC-0001".parse().unwrap());
        index.apply(record(
            0,
            legacy(
                "task",
                "ABC-0001",
                json!({"status": "PLANNED", "revision": 7}),
            ),
        ));
        index.apply(record(
            1,
            legacy("task", "ABC-0002", json!({"status": "LEGACY_ONLY"})),
        ));
        assert_eq!(index.revision(EntityKind::Task, "ABC-0001", RUNS), Some(7));
        assert_eq!(index.revision(EntityKind::Task, "ABC-0002", RUNS), Some(1));
        assert_eq!(index.revision(EntityKind::Task, "ABC-0003", RUNS), None);
        assert_eq!(
            index.status(&task, RUNS),
            Some(CurrentStatus::Known(EntityStatus::Task(
                TaskStatus::Planned
            )))
        );
        assert_eq!(
            index.status(&EntityRef::Task("ABC-0002".parse().unwrap()), RUNS),
            Some(CurrentStatus::Legacy("LEGACY_ONLY".to_owned()))
        );

        index.apply(record(
            2,
            Body::TaskStatus(TaskStatusSet {
                task: "ABC-0001".parse().unwrap(),
                status: TaskStatus::Claimed,
                request: None,
            }),
        ));
        assert!(
            index.answered("move", RUNS).is_none(),
            "no request, no receipt"
        );
        index.apply(record(
            3,
            Body::TaskStatus(TaskStatusSet {
                task: "ABC-0001".parse().unwrap(),
                status: TaskStatus::Running,
                request: Some(stamp("move")),
            }),
        ));
        assert_eq!(index.revision(EntityKind::Task, "ABC-0001", RUNS), Some(9));
        assert_eq!(
            index.status(&task, RUNS),
            Some(CurrentStatus::Known(EntityStatus::Task(
                TaskStatus::Running
            )))
        );
        let (_, receipt) = index.answered("move", RUNS).unwrap();
        assert_eq!(
            (receipt.revision_before, receipt.revision_after, receipt.seq),
            (Some(8), Some(9), 3)
        );
        assert!(
            index
                .tasks()
                .any(|(key, status)| key == "ABC-0001" && status == "RUNNING")
        );
    }

    #[test]
    fn index_files_a_created_entity_and_its_receipt() {
        let mut index = Index::default();
        let row = TaskRow {
            key: "ABC-0004".parse().unwrap(),
            title: "t".to_owned(),
            kind: eawf_model::kind::DeclaredKind::Legacy,
            intent: "i".to_owned(),
            criteria: Vec::new(),
            write_claims: Vec::new(),
            effort_bucket: None,
            status: TaskStatus::Draft,
        };
        index.apply(record(
            5,
            Body::EntityCreated(EntityCreated {
                request: stamp("create"),
                entity: EntityRow::Task(row),
            }),
        ));
        assert_eq!(index.revision(EntityKind::Task, "ABC-0004", RUNS), Some(1));
        let (digest, receipt) = index.answered("create", RUNS).unwrap();
        assert_eq!(*digest, stamp("create").digest);
        assert_eq!(receipt.entity_ref, "ABC-0004");
        assert_eq!(
            (receipt.revision_before, receipt.revision_after),
            (None, Some(1))
        );
        assert!(
            index
                .tasks()
                .any(|(key, status)| key == "ABC-0004" && status == "DRAFT")
        );
        assert!(index.answered("other", RUNS).is_none());
    }

    #[test]
    fn index_revisions_read_a_nested_record_and_continuation_moves() {
        let mut index = Index::default();
        let nested = json!({"status": "PLANNED", "record": {"revision": 4}});
        let moved = json!({"status": "PLANNED", "continuation": [{}, {}]});
        index.apply(record(0, legacy("milestone", "MLS-0001", nested)));
        index.apply(record(1, legacy("milestone", "MLS-0002", moved)));
        assert_eq!(
            index.revision(EntityKind::Milestone, "MLS-0001", RUNS),
            Some(4)
        );
        assert_eq!(
            index.revision(EntityKind::Milestone, "MLS-0002", RUNS),
            Some(3)
        );

        index.apply(record(
            2,
            Body::EntityStatus(EntityStatusSet {
                request: stamp("activate"),
                entity: StatusMove::Milestone(Moved {
                    key: "MLS-0001".parse().unwrap(),
                    from: MilestoneStatus::Planned.try_into().unwrap(),
                    to: MilestoneStatus::Active.try_into().unwrap(),
                }),
            }),
        ));
        let milestone = EntityRef::Milestone("MLS-0001".parse().unwrap());
        assert_eq!(
            index.status(&milestone, RUNS),
            Some(CurrentStatus::Known(EntityStatus::Milestone(
                MilestoneStatus::Active
            )))
        );
        let (_, receipt) = index.answered("activate", RUNS).unwrap();
        assert_eq!(
            (receipt.revision_before, receipt.revision_after),
            (Some(4), Some(5))
        );
    }

    #[test]
    fn index_milestone_plan_prefers_an_applied_revision_else_the_highest_key() {
        let mut index = Index::default();
        let plan = |status: &str| json!({"converted": {"status": status, "milestone": "MLS-0001"}});
        assert_eq!(index.milestone_plan("MLS-0001"), None);
        index.apply(record(
            0,
            legacy("plan_revision", "PRV-0001", plan("VALIDATED")),
        ));
        index.apply(record(
            1,
            legacy("plan_revision", "PRV-0002", plan("SUPERSEDED")),
        ));
        assert_eq!(
            index.milestone_plan("MLS-0001"),
            Some(PlanRevisionStatus::Superseded)
        );
        index.apply(record(
            2,
            legacy("plan_revision", "PRV-0000", plan("APPLIED")),
        ));
        assert_eq!(
            index.milestone_plan("MLS-0001"),
            Some(PlanRevisionStatus::Applied)
        );
        assert_eq!(index.milestone_plan("MLS-0002"), None);
    }
}
