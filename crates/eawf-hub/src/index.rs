//! The in-memory entity index of one repository: every `state` record that
//! recovery replays and every record the writer commits after it,
//! projected by kind, beside the seals and Decision rows of the committed
//! tier. Reads are answered from here, never from the log.
//!
//! The index is a pure projection: [`Index::apply`] takes records in log
//! order and does no input or output, so recovery and the writer feed it
//! the same way and a replay rebuilds the same index.

use std::collections::{BTreeMap, BTreeSet};

use eawf_model::decision::DecisionRow;
use eawf_model::domain::Receipt;
use eawf_model::keys::{BatchKey, Digest, MilestoneKey, RunKey, TaskKey};
use eawf_model::plan::{MilestoneCreateSpec, PlanRevisionProposal, PlannedTask};
use eawf_model::question::{OnSeal, OptionEffect, Question, QuestionStatus};
use eawf_model::rows::{BatchRow, RepoPath};
use eawf_model::run::{RunBinding, RunExitClass, RunRecord};
use eawf_model::seal::{Outcome, Seal};
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, Lifecycle, MilestoneStatus, PlanRevisionStatus,
    RunStatus, TaskStatus,
};
use eawf_model::urn::Urn;
use eawf_store::record::{
    AliasKind, AuditedRef, BatchStep, BatchStepDone, Body, CriterionEvidence, EntityEdit,
    EntityRow, ErrorSide, FailedGate, FindingRecorded, GatedRef, Kind, LegacyDecisionRecord,
    LegacyRef, LoginAuth, MilestoneSealed, Notice, ObjectId, Payload, PlanApplied, Provider,
    QuestionSetOpened, Record, RequestStamp, RunReport, StatusMove, StreamName, Verdict,
};

use serde_json::Value;

use crate::jail::review::REVIEW;
use crate::scheduler::audit::AUDIT;
use crate::scheduler::fix::FIX;
use crate::worker::supervise::delivers;

/// The code of the `run.error` that names a limit the jail could not put on a
/// worker.
const KNOWN_LIMIT: &str = "known_limit";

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
#[derive(Debug, Default, PartialEq)]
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
    /// The row of every entity a create or an applied plan admitted, its
    /// edits applied; its status stays the admitted one, `statuses` holds
    /// the current.
    rows: BTreeMap<(EntityKind, String), EntityRow>,
    /// The Batches of each Milestone in the order the log admitted them,
    /// which for the Batches of a plan is plan order.
    batches_of: BTreeMap<String, Vec<BatchKey>>,
    /// The Tasks of each Batch in the order the log admitted them, which
    /// for the Tasks of a plan is the order it was applied in.
    tasks_of: BTreeMap<String, Vec<TaskKey>>,
    /// The Batch of each Run that was created for a Task of one, under the
    /// Run's key.
    run_batches: BTreeMap<String, BatchKey>,
    /// The last journalled step of each Task under its Batch, then its key.
    steps: BTreeMap<String, BTreeMap<String, BatchStep>>,
    /// The Runs created to audit a Batch.
    audit_runs: BTreeSet<String>,
    /// The provider and the login each Run was last launched on, under the
    /// Run's key.
    providers: BTreeMap<String, (Provider, LoginAuth)>,
    /// The last `audited` step of each Batch.
    audits: BTreeMap<String, AuditedRef>,
    /// The Tasks of each Batch that landed after its last audit, and whether
    /// that was on a commit which that audit did not see.
    unaudited: BTreeMap<String, BTreeMap<String, bool>>,
    /// The Tasks that landed last on the commit the audit before had seen.
    idle: BTreeSet<String>,
    /// The commit each Task of a Batch started at, under both keys: where its
    /// worktree was before the first worker.
    starts: BTreeMap<(String, String), ObjectId>,
    /// The Tasks that had work of an earlier Run which no commit had when a
    /// worker started.
    worked: BTreeSet<String>,
    /// The PLANNED Tasks that a Run claimed and the hub gave back.
    put_back: BTreeSet<String>,
    /// The Runs whose provider did not take their login.
    login_refused: BTreeSet<String>,
    /// The Runs launched since their provider last refused their login.
    launched_since: BTreeSet<String>,
    /// The logins on which one of those completed.
    login_proved: Vec<(Provider, LoginAuth)>,
    /// The findings of each scope under its URN, as they stand now, in the
    /// order they were first recorded.
    findings: BTreeMap<String, Vec<FindingRecorded>>,
    /// The proposal of each submitted PlanRevision.
    plans: BTreeMap<String, PlanRevisionProposal>,
    /// The status a submit or an apply gave each PlanRevision, first over
    /// the legacy row's.
    plan_status: BTreeMap<String, PlanRevisionStatus>,
    /// The key of the applied PlanRevision that filed each Milestone and Task,
    /// which stays the same once a child plan supersedes it. A child leaves
    /// its Milestone as it is.
    filed_by: BTreeMap<(EntityKind, String), String>,
    /// The imported row of each Milestone that a plan put a row of its own in
    /// place of.
    adopted: BTreeMap<String, Value>,
    /// How many `evidence.recorded` records were applied.
    evidence_rows: u64,
    /// The digest of each committed request and its receipt, under its
    /// idempotency key.
    answered: BTreeMap<String, (Digest, Receipt)>,
    /// Each question set the hub opened under its key.
    question_sets: BTreeMap<String, QuestionSetOpened>,
    /// Each notice not cleared under its key, the last filed.
    notices: BTreeMap<String, Notice>,
    /// The last Run created to do the work of each Task of a Batch.
    workers: BTreeMap<String, RunKey>,
    /// The Runs after which each Task became FAILED, in log order.
    failures: BTreeMap<String, Vec<RunKey>>,
    /// What each Run that did not deliver said of it.
    undelivered: BTreeMap<String, Undelivered>,
    /// The Tasks the hub made to fix the findings of an audit.
    fix_tasks: BTreeSet<String>,
    /// The FAILED Batches whose Milestone got no plan since.
    stopped: BTreeSet<String>,
    /// When the last plan of each Milestone was applied.
    planned_at: BTreeMap<String, String>,
    /// How each Run went.
    ways: BTreeMap<String, RunWay>,
    /// Each audit that came to a verdict, in log order.
    audit_log: Vec<AuditLogged>,
}

/// What a Run reported that did not deliver the work of its Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Undelivered {
    /// The summary of its report.
    pub summary: String,
    /// The criteria it did not meet.
    pub unmet: Vec<String>,
    /// The title and the intro of the questions it asks.
    pub asks: Option<(String, Option<String>)>,
}

/// How a Run went, as the `run` stream has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunWay {
    /// How its worker ended.
    pub class: Option<RunExitClass>,
    /// The last error the hub recorded about it: its code and its text.
    pub error: Option<(String, String)>,
    /// What its worker, or the pre-commit hook, printed last.
    pub printed: Vec<String>,
    /// How the gates ended on its commit.
    pub gated: Option<GatedRef>,
    /// The verdict of its report.
    pub verdict: Option<Verdict>,
    /// The times its worker was at work, from and to.
    pub worked: Vec<(String, String)>,
    /// When its worker began to work, while it does.
    since: Option<String>,
    /// The last time it was heard of.
    seen: Option<String>,
}

impl RunWay {
    /// Takes in the move to `status` at the time `at`.
    fn moved(&mut self, status: RunStatus, class: Option<RunExitClass>, at: &str) {
        self.class = class.or(self.class);
        if status == RunStatus::Running {
            self.since = Some(at.to_owned());
            self.seen = Some(at.to_owned());
        } else if let Some(since) = self.since.take() {
            // The hub that finds a Run interrupted may have been down for
            // long, and the worker with it.
            let seen = self.seen.take();
            let seen = seen.filter(|_| status == RunStatus::Interrupted);
            self.worked
                .push((since, seen.unwrap_or_else(|| at.to_owned())));
        }
    }
}

/// One audit of a Batch that came to a verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuditLogged {
    /// When.
    pub at: String,
    /// The Batch.
    pub batch: BatchKey,
    /// Its round.
    pub round: u32,
    /// Whether it passed.
    pub passed: bool,
    /// The gates that failed.
    pub failed: Vec<FailedGate>,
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
                let is_put_back = set.status == TaskStatus::Planned
                    && set.request.is_none()
                    && self.task_status.get(&key) == Some(&TaskStatus::Claimed);
                if is_put_back {
                    self.put_back.insert(key.clone());
                } else {
                    self.put_back.remove(&key);
                }
                if set.status == TaskStatus::Failed
                    && let Some(run) = self.workers.get(&key)
                {
                    let failures = self.failures.entry(key.clone()).or_default();
                    if failures.last() != Some(run) {
                        failures.push(run.clone());
                    }
                }
                let status = EntityStatus::Task(set.status);
                self.status_set(seq, at, set.request.as_ref(), EntityKind::Task, key, status);
            }
            Body::RunStatus(set) => {
                let key = set.run.to_string();
                self.way(&key).moved(set.status, set.exit_class, at);
                if matches!(
                    set.exit_class,
                    Some(RunExitClass::LoginExpired | RunExitClass::AuthMismatch)
                ) {
                    self.login_refused.insert(key.clone());
                    if let Some(login) = self.providers.get(&key) {
                        let providers = &self.providers;
                        self.launched_since
                            .retain(|run| providers.get(run) != Some(login));
                        self.login_proved.retain(|proved| proved != login);
                    }
                }
                if set.status == RunStatus::Completed
                    && self.launched_since.contains(&key)
                    && let Some(login) = self.providers.get(&key)
                    && !self.login_proved.contains(login)
                {
                    self.login_proved.push(*login);
                }
                let status = EntityStatus::Run(set.status);
                self.status_set(seq, at, set.request.as_ref(), EntityKind::Run, key, status);
            }
            Body::EntityCreated(created) => self.created(seq, at, &created.request, created.entity),
            Body::EntityEdited(edited) => self.edited(seq, at, &edited.request, &edited.edit),
            Body::EntityStatus(set) => self.moved(seq, at, &set.request, &set.entity),
            Body::PlanSubmitted(plan) => {
                for replaced in self.replaced_by(&plan.proposal) {
                    self.supersede_validated(&replaced);
                }
                let key = plan.proposal.key.to_string();
                let (before, after) = self.plan_moved(&key, plan.status);
                self.plans.insert(key.clone(), *plan.proposal);
                self.answer(seq, at, &plan.request, key, before, Some(after));
            }
            Body::PlanApplied(applied) => self.applied(seq, at, *applied),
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
                for question in &opened.questions {
                    self.plan_cancelled(question);
                }
                self.question_sets.insert(key, *opened);
            }
            Body::Notice(notice) => {
                if notice.cleared {
                    self.notices.remove(&notice.key);
                } else {
                    self.notices.insert(notice.key.clone(), notice);
                }
            }
            Body::FindingRecorded(recorded) => {
                let scope = recorded.scope_ref.to_string();
                let standing = self.findings.entry(scope).or_default();
                let same = |one: &&mut FindingRecorded| {
                    one.finding.lens == recorded.finding.lens
                        && one.finding.id == recorded.finding.id
                };
                match standing.iter_mut().find(same) {
                    Some(earlier) => *earlier = *recorded,
                    None => standing.push(*recorded),
                }
            }
            // An audit is a step of its Batch and moves no Task's place.
            Body::BatchStep(step) => {
                if let Some(task) = &step.task {
                    let batch = step.batch.to_string();
                    match &step.step {
                        BatchStepDone::Dispatched(dispatched) => {
                            if dispatched.had_changes {
                                self.worked.insert(task.to_string());
                            }
                            if let Some(head) = &dispatched.head {
                                self.starts
                                    .entry((batch, task.to_string()))
                                    .or_insert_with(|| head.clone());
                            }
                        }
                        BatchStepDone::Landed(landed) => {
                            let audit = self.audits.get(&batch);
                            let is_new = audit.is_none_or(|audit| audit.commit != landed.sha);
                            if is_new {
                                self.idle.remove(task.as_str());
                            } else {
                                self.idle.insert(task.to_string());
                            }
                            let of_batch = self.unaudited.entry(batch).or_default();
                            of_batch.insert(task.to_string(), is_new);
                        }
                        BatchStepDone::Reported(reported) => {
                            if let Some(run) = &step.run {
                                let way = self.way(run.as_str());
                                way.verdict = Some(reported.verdict);
                                // What ended a turn before the report is over.
                                way.error = None;
                            }
                        }
                        BatchStepDone::Gated(gated) => {
                            if let Some(run) = &step.run {
                                self.way(run.as_str()).gated = Some(gated.clone());
                            }
                        }
                        BatchStepDone::Committed(_) | BatchStepDone::Audited(_) => {}
                    }
                    self.steps
                        .entry(step.batch.to_string())
                        .or_default()
                        .insert(task.to_string(), step);
                } else if let BatchStepDone::Audited(audited) = step.step {
                    self.unaudited.remove(step.batch.as_str());
                    self.audit_log.push(AuditLogged {
                        at: at.to_owned(),
                        batch: step.batch.clone(),
                        round: audited.round,
                        passed: audited.verdict == Verdict::Pass,
                        failed: audited.failed.clone(),
                    });
                    self.audits.insert(step.batch.to_string(), audited);
                }
            }
            Body::RunLaunch(launch) => {
                let run = launch.run.to_string();
                self.launched_since.insert(run.clone());
                self.providers.insert(run, (launch.provider, launch.auth));
            }
            Body::RunReport(stored) => self.reported(*stored),
            Body::RunError(error) => {
                let way = self.way(error.run.as_str());
                match error.class {
                    ErrorSide::Worker => way.printed.push(error.message),
                    // The Run goes on under such a limit.
                    _ if error.code == KNOWN_LIMIT => {}
                    ErrorSide::Hub | ErrorSide::Provider | ErrorSide::Host => {
                        way.error = Some((error.code, error.message));
                    }
                }
            }
            Body::RunPhase(phase) => self.heard(phase.run.as_str(), at),
            Body::RunSession(session) => self.heard(session.run.as_str(), at),
            Body::RunCheckpoint(checkpoint) => self.heard(checkpoint.run.as_str(), at),
            Body::Usage(usage) => self.heard(usage.run.as_str(), at),
            // Other runtime and jail records project into no entity this index
            // serves; they are counted above.
            Body::RunOpen(_)
            | Body::LoginPaused(_)
            | Body::RateLimit(_)
            | Body::RunStall(_)
            | Body::BudgetCrossing(_)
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

    /// How the Run `run` went so far.
    fn way(&mut self, run: &str) -> &mut RunWay {
        self.ways.entry(run.to_owned()).or_default()
    }

    /// Takes in that the worker of `run` was there at the time `at`.
    fn heard(&mut self, run: &str, at: &str) {
        self.way(run).seen = Some(at.to_owned());
    }

    /// Keeps what a report says that does not deliver the work of its Task.
    fn reported(&mut self, stored: RunReport) {
        let report = stored.report;
        if delivers(&report) {
            return;
        }
        let unmet = report
            .criteria
            .iter()
            .filter(|criterion| criterion.outcome != Outcome::Met)
            .map(|criterion| criterion.id.to_string())
            .collect();
        let said = Undelivered {
            summary: report.summary,
            unmet,
            asks: report.question_set.map(|set| (set.title, set.intro)),
        };
        self.undelivered.insert(stored.run.to_string(), said);
    }

    fn created(&mut self, seq: u64, at: &str, request: &RequestStamp, row: EntityRow) {
        if let EntityRow::Run(run) = &row
            && let Some(batch) = self.batch_at_creation(run)
        {
            self.run_batches.insert(run.key.to_string(), batch);
            if let RunBinding::Task(task) = &run.binding
                && request.operation != AUDIT
                && request.operation != REVIEW
            {
                self.workers.insert(task.to_string(), run.key.clone());
            }
        }
        if let EntityRow::Task(task) = &row
            && request.operation == FIX
        {
            self.fix_tasks.insert(task.key.to_string());
        }
        if let EntityRow::Run(run) = &row
            && request.operation == AUDIT
        {
            self.audit_runs.insert(run.key.to_string());
        }
        let (key, before, after) = self.admit(row);
        self.answer(seq, at, request, key, before, Some(after));
    }

    /// The Batch the Run `run`, whose record is being applied, is created
    /// for: the one its Task has at this place in the log.
    fn batch_at_creation(&self, run: &RunRecord) -> Option<BatchKey> {
        let RunBinding::Task(task) = &run.binding else {
            return None;
        };
        match self.row(EntityKind::Task, task.as_str())? {
            EntityRow::Task(row) => row.batch.clone(),
            EntityRow::Track(_)
            | EntityRow::Milestone(_)
            | EntityRow::Batch(_)
            | EntityRow::Run(_) => None,
        }
    }

    /// Folds one applied plan. The new rows go in before the cancelled
    /// Tasks go out, so a Batch counts as emptied on all its Tasks.
    fn applied(&mut self, seq: u64, at: &str, applied: PlanApplied) {
        let key = applied.plan.to_string();
        let (before, after) = self.plan_moved(&key, PlanRevisionStatus::Applied);
        if let Some(parent) = &applied.supersedes {
            self.plan_moved(parent.as_str(), PlanRevisionStatus::Superseded);
        }
        let milestone = applied.milestone.key.to_string();
        for batch in self.batches_of.get(&milestone).into_iter().flatten() {
            self.stopped.remove(batch.as_str());
        }
        self.planned_at.insert(milestone, at.to_owned());
        self.supersede_open(&applied.milestone.key);
        let (milestone, _, _) = self.admit(EntityRow::Milestone(applied.milestone));
        if applied.supersedes.is_none() {
            self.filed_by
                .insert((EntityKind::Milestone, milestone), key.clone());
        }
        for batch in applied.batches {
            self.admit(EntityRow::Batch(batch));
        }
        for task in applied.tasks {
            let (task, _, _) = self.admit(EntityRow::Task(Box::new(task)));
            self.filed_by.insert((EntityKind::Task, task), key.clone());
        }
        self.cancel(&applied.cancelled);
        if let Some(request) = &applied.request {
            self.answer(seq, at, request, key, before, Some(after));
        }
    }

    /// Moves the PlanRevision `key` to `status` and returns its revision
    /// before and after.
    fn plan_moved(&mut self, key: &str, status: PlanRevisionStatus) -> (Option<u64>, u64) {
        self.plan_status.insert(key.to_owned(), status);
        self.bump(EntityKind::PlanRevision, key, 1)
    }

    /// The VALIDATED plans of `milestone`, in key order.
    pub(crate) fn validated_for(
        &self,
        milestone: &MilestoneKey,
    ) -> impl Iterator<Item = &PlanRevisionProposal> {
        self.plans()
            .filter(move |(plan, status)| {
                *status == PlanRevisionStatus::Validated && plan.body.milestone.key == *milestone
            })
            .map(|(plan, _)| plan)
    }

    /// The keys of the VALIDATED plans the submit of `child` replaces: its
    /// parent and the other children of that parent, as only one of them
    /// can be applied. A plan of another Milestone is never replaced.
    fn replaced_by(&self, child: &PlanRevisionProposal) -> Vec<String> {
        let Some(parent) = &child.parent_key else {
            return Vec::new();
        };
        self.validated_for(&child.body.milestone.key)
            .filter(|plan| plan.key == *parent || plan.parent_key.as_ref() == Some(parent))
            .map(|plan| plan.key.to_string())
            .collect()
    }

    /// Supersedes every VALIDATED plan of `milestone`, as none can be
    /// applied once another plan is, or once the Milestone is CANCELLED.
    fn supersede_open(&mut self, milestone: &MilestoneKey) {
        let open: Vec<String> = self
            .validated_for(milestone)
            .map(|plan| plan.key.to_string())
            .collect();
        for plan in open {
            self.supersede_validated(&plan);
        }
    }

    /// Moves the PlanRevision `key` from VALIDATED to SUPERSEDED and
    /// withdraws the plan question that still waits for its answer. Returns
    /// whether the plan was VALIDATED; any other plan stays as it is.
    fn supersede_validated(&mut self, key: &str) -> bool {
        if self.plan_status.get(key) != Some(&PlanRevisionStatus::Validated) {
            return false;
        }
        self.plan_moved(key, PlanRevisionStatus::Superseded);
        let asked = self.question_sets.values_mut();
        for question in asked.flat_map(|opened| &mut opened.questions) {
            if question.status == QuestionStatus::Waiting
                && matches!(&question.on_seal, OnSeal::ApplyPlan { plan } if plan.as_str() == key)
            {
                question.status = QuestionStatus::Withdrawn;
            }
        }
        true
    }

    /// Folds the answer that cancels a plan, when `question` holds one: the
    /// plan is SUPERSEDED and its Milestone, while PLANNED, CANCELLED, which
    /// supersedes every other plan open for it and cancels its PLANNED
    /// Batches with their open Tasks. The sealed question is the one record
    /// of it all.
    fn plan_cancelled(&mut self, question: &Question) {
        let OnSeal::ApplyPlan { plan } = &question.on_seal else {
            return;
        };
        if question.status != QuestionStatus::Sealed
            || question.outcome() != Some(OptionEffect::Reject)
            || !self.supersede_validated(plan.as_str())
        {
            return;
        }
        let Some(proposal) = self.plans.get(plan.as_str()) else {
            return;
        };
        let milestone = proposal.body.milestone.key.clone();
        let planned = EntityStatus::Milestone(MilestoneStatus::Planned);
        if self.current_status(&EntityRef::Milestone(milestone.clone()))
            == Some(CurrentStatus::Known(planned))
        {
            self.bump(EntityKind::Milestone, milestone.as_str(), 0);
            let cancelled = EntityStatus::Milestone(MilestoneStatus::Cancelled);
            self.set_status(EntityKind::Milestone, milestone.to_string(), cancelled);
            self.supersede_open(&milestone);
            let planned = EntityStatus::Batch(BatchStatus::Planned);
            let batches: Vec<BatchKey> = self
                .batches_there(milestone.as_str())
                .filter(|row| {
                    self.statuses.get(&(EntityKind::Batch, row.key.to_string())) == Some(&planned)
                })
                .map(|row| row.key.clone())
                .collect();
            let tasks: Vec<TaskKey> = batches
                .iter()
                .flat_map(|batch| self.batch_tasks(batch.as_str()))
                .filter(|task| {
                    let status = self.task_status.get(task.as_str());
                    status.is_some_and(|status| !is_terminal(*status))
                })
                .cloned()
                .collect();
            self.set_cancelled(&tasks, batches);
        }
    }

    /// Moves each of `tasks` to CANCELLED, and each PLANNED Batch that
    /// leaves without a Task that is not.
    fn cancel(&mut self, tasks: &[TaskKey]) {
        let emptied = self.emptied_by(tasks);
        self.set_cancelled(tasks, emptied);
    }

    /// Moves each of `tasks` and `batches` to CANCELLED.
    fn set_cancelled(&mut self, tasks: &[TaskKey], batches: Vec<BatchKey>) {
        for task in tasks {
            self.bump(EntityKind::Task, task.as_str(), 0);
            let cancelled = EntityStatus::Task(TaskStatus::Cancelled);
            self.set_status(EntityKind::Task, task.to_string(), cancelled);
        }
        for batch in batches {
            self.bump(EntityKind::Batch, batch.as_str(), 0);
            let cancelled = EntityStatus::Batch(BatchStatus::Cancelled);
            self.set_status(EntityKind::Batch, batch.to_string(), cancelled);
        }
    }

    /// The PLANNED Batches that hold no Task but CANCELLED ones once each
    /// of `tasks` is CANCELLED, in the order of `tasks`.
    pub(crate) fn emptied_by(&self, tasks: &[TaskKey]) -> Vec<BatchKey> {
        let mut emptied = Vec::new();
        for task in tasks {
            let Some(EntityRow::Task(row)) = self.row(EntityKind::Task, task.as_str()) else {
                continue;
            };
            let Some(batch) = &row.batch else {
                continue;
            };
            let planned = self.statuses.get(&(EntityKind::Batch, batch.to_string()))
                == Some(&EntityStatus::Batch(BatchStatus::Planned));
            let mut held = self.batch_tasks(batch.as_str()).iter();
            let is_empty = held.all(|held| {
                tasks.contains(held)
                    || self.task_status.get(held.as_str()) == Some(&TaskStatus::Cancelled)
            });
            if planned && is_empty && !emptied.contains(batch) {
                emptied.push(batch.clone());
            }
        }
        emptied
    }

    /// Files `row` with its status as the entity's row, in place of an
    /// earlier or an imported one, and returns its key and its revision
    /// before and after.
    fn admit(&mut self, row: EntityRow) -> (String, Option<u64>, u64) {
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
        match &row {
            EntityRow::Batch(row) => {
                // A plan that adopts a Batch gives it its place too.
                let batches = self
                    .batches_of
                    .entry(row.milestone.to_string())
                    .or_default();
                batches.retain(|batch| *batch != row.key);
                batches.push(row.key.clone());
            }
            EntityRow::Task(row) => {
                if let Some(batch) = &row.batch {
                    self.tasks_of
                        .entry(batch.to_string())
                        .or_default()
                        .push(row.key.clone());
                }
            }
            EntityRow::Track(_) | EntityRow::Milestone(_) | EntityRow::Run(_) => {}
        }
        // A plan can adopt an imported Milestone or DRAFT Task; the reads
        // would answer its old row beside the new one.
        if let Some(rows) = kind
            .collection()
            .and_then(|collection| self.entities.get_mut(collection))
        {
            let imported = rows.remove(&key);
            if let Some(imported) = imported.filter(|_| kind == EntityKind::Milestone) {
                self.adopted.insert(key.clone(), imported);
            }
        }
        self.rows.insert((kind, key.clone()), row);
        (key, before, after)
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
        if status == EntityStatus::Batch(BatchStatus::Failed) {
            self.stopped.insert(key.clone());
        }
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
            .filter(|(_, proposal)| proposal.body.milestone.key.as_str() == milestone)
            .map(|(key, _)| (key.as_str(), self.plan_status.get(key).copied()));
        let imported = self
            .entities(PLAN_COLLECTION)
            .filter(|(_, row)| converted(row, "milestone") == Some(milestone))
            .map(|(key, row)| {
                let status = self.plan_status.get(key).copied().or_else(|| {
                    let raw = converted(row, STATUS_FIELD)?;
                    serde_json::from_value(Value::String(raw.to_owned())).ok()
                });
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

    /// Returns the proposal of the PlanRevision `key` with its current
    /// status; `None` for one that was not submitted through the hub, an
    /// imported one included.
    #[must_use]
    pub fn plan(&self, key: &str) -> Option<(&PlanRevisionProposal, PlanRevisionStatus)> {
        Some((self.plans.get(key)?, *self.plan_status.get(key)?))
    }

    /// Returns the proposal of every PlanRevision submitted through the hub
    /// with its current status, in key order.
    pub fn plans(&self) -> impl Iterator<Item = (&PlanRevisionProposal, PlanRevisionStatus)> {
        self.plans
            .iter()
            .filter_map(|(key, proposal)| Some((proposal, *self.plan_status.get(key)?)))
    }

    /// The proposal of the applied plan that filed `key` of `kind`.
    fn filing_plan(&self, kind: EntityKind, key: &str) -> Option<&PlanRevisionProposal> {
        self.plans.get(self.filed_by.get(&(kind, key.to_owned()))?)
    }

    /// Returns the imported row of the Milestone `key` that a plan put a row of
    /// its own in place of; `None` for any other Milestone.
    #[must_use]
    pub fn adopted_milestone(&self, key: &str) -> Option<&Value> {
        self.adopted.get(key)
    }

    /// Returns the Milestone `key` as the first plan applied to it states it;
    /// `None` for one that no plan submitted through the hub filed.
    #[must_use]
    pub fn planned_milestone(&self, key: &str) -> Option<&MilestoneCreateSpec> {
        let plan = self.filing_plan(EntityKind::Milestone, key)?;
        Some(&plan.body.milestone)
    }

    /// Returns the Task `key` as the applied plan that filed it states it;
    /// `None` for one that no plan submitted through the hub filed.
    #[must_use]
    pub fn planned_task(&self, key: &str) -> Option<&PlannedTask> {
        let plan = self.filing_plan(EntityKind::Task, key)?;
        let mut tasks = plan.body.tasks.iter();
        tasks.find(|task| task.urn.key().as_str() == key)
    }

    /// Returns the row a create or an applied plan admitted for `key` of
    /// `kind`, its edits applied and its status the admitted one; `None`
    /// for an imported entity.
    #[must_use]
    pub fn row(&self, kind: EntityKind, key: &str) -> Option<&EntityRow> {
        self.rows.get(&(kind, key.to_owned()))
    }

    /// Returns the Batches of the Milestone `milestone` in the order the
    /// log admitted them, plan order for those of a plan, the cancelled
    /// ones included; an imported Batch is left out.
    #[must_use]
    pub fn milestone_batches(&self, milestone: &str) -> &[BatchKey] {
        self.batches_of.get(milestone).map_or(&[], Vec::as_slice)
    }

    /// The rows of [`Index::milestone_batches`] that are not CANCELLED.
    pub(crate) fn batches_there(&self, milestone: &str) -> impl Iterator<Item = &BatchRow> {
        let cancelled = EntityStatus::Batch(BatchStatus::Cancelled);
        self.milestone_batches(milestone)
            .iter()
            .filter_map(|key| match self.row(EntityKind::Batch, key.as_str())? {
                EntityRow::Batch(row) => Some(row),
                EntityRow::Track(_)
                | EntityRow::Milestone(_)
                | EntityRow::Task(_)
                | EntityRow::Run(_) => None,
            })
            .filter(move |row| {
                self.statuses.get(&(EntityKind::Batch, row.key.to_string())) != Some(&cancelled)
            })
    }

    /// Returns the Tasks of the Batch `batch` in the order the log admitted
    /// them, the cancelled ones included; an imported Task is left out.
    #[must_use]
    pub fn batch_tasks(&self, batch: &str) -> &[TaskKey] {
        self.tasks_of.get(batch).map_or(&[], Vec::as_slice)
    }

    /// Returns the Batch the Run `run` was created for; `None` for a Run whose
    /// Task had none then, also when a plan has put the Task in a Batch since,
    /// which it does only once the Run has ended.
    #[must_use]
    pub fn run_batch(&self, run: &str) -> Option<&BatchKey> {
        self.run_batches.get(run)
    }

    /// Returns the last journalled step of each Task of the Batch `batch`
    /// that has one, under the Task's key. `_runs` proves the `run` stream
    /// that holds the steps is applied.
    #[must_use]
    pub fn last_steps(
        &self,
        batch: &str,
        _runs: RunsLoaded,
    ) -> Option<&BTreeMap<String, BatchStep>> {
        self.steps.get(batch)
    }

    /// Whether the Run `run` was created to audit a Batch: it is bound to a
    /// Task and does none of its work.
    #[must_use]
    pub fn is_audit_run(&self, run: &str) -> bool {
        self.audit_runs.contains(run)
    }

    /// Returns the provider the Run `run` was last launched on; `None` for
    /// one that never was. `_runs` proves the `run` stream that holds it is
    /// applied.
    #[must_use]
    pub fn launched_on(&self, run: &str, _runs: RunsLoaded) -> Option<Provider> {
        self.providers.get(run).map(|(provider, _)| *provider)
    }

    /// Returns the last audit of the Batch `batch` that came to a verdict.
    /// `_runs` proves the `run` stream that holds it is applied.
    #[must_use]
    pub fn last_audit(&self, batch: &str, _runs: RunsLoaded) -> Option<&AuditedRef> {
        self.audits.get(batch)
    }

    /// Whether a Task of the Batch `batch` landed after its last audit, or
    /// landed and no audit followed. A Task that was to fix findings is none
    /// when the branch is where that audit saw it, as the next one would be of
    /// the same commit.
    /// `_runs` proves the `run` stream that holds both is applied.
    #[must_use]
    pub fn has_landed_since_audit(&self, batch: &str, _runs: RunsLoaded) -> bool {
        let mut landed = self.unaudited.get(batch).into_iter().flatten();
        landed.any(|(task, is_new)| *is_new || !self.is_fix_task(task))
    }

    /// Whether the Task `task` landed with the branch of its Batch where the
    /// last audit before had seen it. `_runs` proves the `run` stream that
    /// holds both is applied.
    pub(crate) fn is_idle(&self, task: &str, _runs: RunsLoaded) -> bool {
        self.idle.contains(task)
    }

    /// Returns the paths the Task `task` may write; none for one that is only
    /// imported.
    pub(crate) fn write_claims(&self, task: &str) -> &[RepoPath] {
        match self.row(EntityKind::Task, task) {
            Some(EntityRow::Task(row)) => &row.write_claims,
            _ => &[],
        }
    }

    /// Returns the commit the worktree of the Task `task` was at before the
    /// first worker it had in the Batch `batch`; `None` when no step names it.
    /// `_runs` proves the `run` stream that holds the steps is applied.
    #[must_use]
    pub fn task_start(&self, batch: &str, task: &str, _runs: RunsLoaded) -> Option<&ObjectId> {
        self.starts.get(&(batch.to_owned(), task.to_owned()))
    }

    /// Whether a Run of the Task `task` left work that no commit had when the
    /// next one started. `_runs` proves the `run` stream that says so is
    /// applied.
    pub(crate) fn has_worked(&self, task: &str, _runs: RunsLoaded) -> bool {
        self.worked.contains(task)
    }

    /// Whether the Task `task` is PLANNED because the hub gave it back after a
    /// Run had claimed it and was never at work.
    #[must_use]
    pub fn is_put_back(&self, task: &str) -> bool {
        self.put_back.contains(task)
    }

    /// Returns the Runs that ended because their provider did not take their
    /// login. `_runs` proves the `run` stream that says so is applied.
    #[must_use]
    pub const fn login_refused(&self, _runs: RunsLoaded) -> &BTreeSet<String> {
        &self.login_refused
    }

    /// Returns the logins that a completed Run was launched on since their
    /// provider last refused them, if it ever did. `_runs` proves the `run`
    /// stream that says so is applied.
    #[must_use]
    pub fn login_proved(&self, _runs: RunsLoaded) -> &[(Provider, LoginAuth)] {
        &self.login_proved
    }

    /// Returns the Runs after which the Task `task` became FAILED, in log
    /// order.
    pub(crate) fn failures(&self, task: &str) -> &[RunKey] {
        self.failures.get(task).map_or(&[], Vec::as_slice)
    }

    /// Returns what the Run `run` reported in place of work that is done;
    /// `None` for one that delivered or whose report the log keeps elsewhere
    /// for its size.
    pub(crate) fn undelivered(&self, run: &str) -> Option<&Undelivered> {
        self.undelivered.get(run)
    }

    /// Returns how the Run `run` went; `None` when it did not begin. `_runs`
    /// proves the `run` stream that says so is applied.
    pub(crate) fn run_way(&self, run: &str, _runs: RunsLoaded) -> Option<&RunWay> {
        self.ways.get(run)
    }

    /// Whether the hub made the Task `task` to fix the findings of an audit.
    pub(crate) fn is_fix_task(&self, task: &str) -> bool {
        self.fix_tasks.contains(task)
    }

    /// Whether the Batch `batch` is FAILED and no plan of its Milestone was
    /// applied since.
    pub(crate) fn is_stopped(&self, batch: &str) -> bool {
        self.stopped.contains(batch)
    }

    /// Returns when the last plan of the Milestone `milestone` was applied.
    pub(crate) fn planned_at(&self, milestone: &str) -> Option<&str> {
        self.planned_at.get(milestone).map(String::as_str)
    }

    /// Returns each audit that came to a verdict, in log order. `_runs` proves
    /// the `run` stream that holds them is applied.
    pub(crate) fn audit_log(&self, _runs: RunsLoaded) -> &[AuditLogged] {
        &self.audit_log
    }

    /// Returns the findings of `scope`, such as the URN of a Batch, as they
    /// stand now, in the order they were first recorded.
    #[must_use]
    pub fn findings(&self, scope: &Urn) -> &[FindingRecorded] {
        self.findings
            .get(&scope.to_string())
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the Milestone of the Batch `batch`; `None` for an imported
    /// or unknown Batch.
    #[must_use]
    pub fn batch_milestone(&self, batch: &str) -> Option<&MilestoneKey> {
        match self.row(EntityKind::Batch, batch)? {
            EntityRow::Batch(row) => Some(&row.milestone),
            EntityRow::Track(_)
            | EntityRow::Milestone(_)
            | EntityRow::Task(_)
            | EntityRow::Run(_) => None,
        }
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

    /// Returns the rows created or applied through the hub, in kind and
    /// key order; an imported entity has none.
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
    use eawf_model::finding::{FindingDisposition, FindingLens};
    use eawf_model::rows::TaskRow;
    use eawf_model::status::{
        EntityRef, EntityStatus, MilestoneStatus, PlanRevisionStatus, TaskStatus,
    };
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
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
            batch: None,
            depends_on: Vec::new(),
            gates: Vec::new(),
            exclusive: false,
            status: TaskStatus::Draft,
        };
        index.apply(record(
            5,
            Body::EntityCreated(EntityCreated {
                request: stamp("create"),
                entity: EntityRow::Task(Box::new(row)),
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

    fn finding(scope: &str, lens: &str, id: &str, disposition: &str) -> Body {
        let recorded = json!({
            "scope_ref": Urn::new(UrnTarget::Entity {
                workspace: "ABC".parse().unwrap(),
                project: "ABC".parse().unwrap(),
                repository: "ABC".parse().unwrap(),
                key: EntityKey::Batch(scope.parse().unwrap()),
            })
            .unwrap(),
            "finding": {
                "id": id, "lens": lens, "criterion_id": null, "rule_id": null,
                "kind": "defect", "severity": "major", "paths": [], "evidence": "e",
                "disposition": disposition, "fix_commit_tree": null,
            },
        });
        Body::FindingRecorded(Box::new(serde_json::from_value(recorded).unwrap()))
    }

    #[test]
    fn index_keeps_the_last_record_of_each_scope_lens_and_finding_id() {
        let mut index = Index::default();
        for (seq, body) in [
            finding("BAT-0001", "audit", "R1-01", "open"),
            finding("BAT-0001", "audit", "R1-02", "open"),
            finding("BAT-0001", "review", "R1-01", "escalated"),
            finding("BAT-0002", "audit", "R1-01", "rebutted"),
            finding("BAT-0001", "audit", "R1-01", "fixed"),
        ]
        .into_iter()
        .enumerate()
        {
            index.apply(record(u64::try_from(seq).unwrap(), body));
        }
        let Body::FindingRecorded(asked) = finding("BAT-0001", "audit", "R9-01", "open") else {
            unreachable!("finding makes a finding.recorded body");
        };
        let standing: Vec<_> = index
            .findings(&asked.scope_ref)
            .iter()
            .map(|one| {
                let finding = &one.finding;
                (finding.lens, finding.id.as_str(), finding.disposition)
            })
            .collect();
        assert_eq!(
            standing,
            [
                (FindingLens::Audit, "R1-01", FindingDisposition::Fixed),
                (FindingLens::Audit, "R1-02", FindingDisposition::Open),
                (FindingLens::Review, "R1-01", FindingDisposition::Escalated),
            ]
        );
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
