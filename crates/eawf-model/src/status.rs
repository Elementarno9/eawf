//! The status sets and transition tables of each entity, the rule of who
//! takes each edge, the guards of the guarded edges and the
//! `TransitionRequest` of `domain.transition.apply`.
//!
//! Every status set is closed: a value outside it fails to deserialize.
//! [`check_transition`] is the one place an edge is judged, whoever sends
//! the request: a pair with no edge is `illegal_transition`; an edge only
//! the hub takes, typed by a session, is `transition_guard_failed` naming
//! the hub step; a failing guard is `transition_guard_failed` naming the
//! guard.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ErrorCode;
use crate::keys::{BatchKey, KeyKind, MilestoneKey, RunKey, TaskKey, TrackKey};

/// A closed status set and its edge table.
pub trait Lifecycle: Copy + Eq + std::fmt::Debug + 'static {
    /// The entity whose statuses these are.
    const KIND: KeyKind;
    /// Every status of the set.
    const ALL: &'static [Self];

    /// Returns the upper-case name the wire carries.
    fn as_str(self) -> &'static str;

    /// Returns whether an edge leads from `self` to `to`.
    fn has_edge(self, to: Self) -> bool;

    /// Accepts the pair when an edge leads from `self` to `to`.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionRefusal::Illegal`] when no edge does.
    fn check_edge(self, to: Self) -> Result<(), TransitionRefusal> {
        if self.has_edge(to) {
            Ok(())
        } else {
            Err(TransitionRefusal::Illegal {
                entity: Self::KIND,
                from: self.as_str(),
                to: to.as_str(),
            })
        }
    }
}

/// Declares one closed status enum and its [`Lifecycle`] impl from one row
/// per status, so the wire name and the `ALL` list cannot drift apart.
macro_rules! status_set {
    (
        $(#[$doc:meta])* $name:ident, $kind:expr, $has_edge:expr;
        $($(#[$vdoc:meta])* $variant:ident = $wire:literal,)*
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum $name {
            $(
                $(#[$vdoc])*
                #[serde(rename = $wire)]
                $variant,
            )*
        }

        impl Lifecycle for $name {
            const KIND: KeyKind = $kind;
            const ALL: &'static [Self] = &[$(Self::$variant,)*];

            fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                }
            }

            fn has_edge(self, to: Self) -> bool {
                let has_edge: fn(Self, Self) -> bool = $has_edge;
                has_edge(self, to)
            }
        }
    };
}

status_set! {
    /// The status of a Track.
    TrackStatus, KeyKind::Track, |from, to| in_table(TRACK_EDGES, from, to);
    /// Open for new Milestones.
    Active = "ACTIVE",
    /// Closed; holds no PLANNED or ACTIVE Milestone.
    Retired = "RETIRED",
}

status_set! {
    /// The status of a Milestone. SEALED, ACCEPTED and RELEASED are derived
    /// from git and the hosting service, never stored; a SEALED Milestone
    /// whose pull request closed unmerged is abandoned, which is derived
    /// too and is no status.
    MilestoneStatus, KeyKind::Milestone, |from, to| in_table(MILESTONE_EDGES, from, to);
    /// Waiting for its plan.
    Planned = "PLANNED",
    /// Delivering its Batches.
    Active = "ACTIVE",
    /// Its seal commit is written.
    Sealed = "SEALED",
    /// A commit adding its seal file is in the integration branch.
    Accepted = "ACCEPTED",
    /// A release tag contains that commit and every target is observed.
    Released = "RELEASED",
    /// Cancelled on an operator answer; no seal is written.
    Cancelled = "CANCELLED",
}

status_set! {
    /// The status of a Batch.
    BatchStatus, KeyKind::Batch, |from, to| in_table(BATCH_EDGES, from, to);
    /// Appended, not started.
    Planned = "PLANNED",
    /// Its Tasks are being delivered.
    Active = "ACTIVE",
    /// Delivered and audited, waiting to land.
    ReadyToMerge = "READY_TO_MERGE",
    /// Landing on the Milestone branch.
    Merging = "MERGING",
    /// Landed; its records are not reconciled yet.
    MergedPendingReconciliation = "MERGED_PENDING_RECONCILIATION",
    /// Landed and reconciled.
    Completed = "COMPLETED",
    /// Cancelled with its Milestone.
    Cancelled = "CANCELLED",
    /// Failed.
    Failed = "FAILED",
}

status_set! {
    /// The status of a Task.
    TaskStatus, KeyKind::Task, |from, to| in_table(TASK_EDGES, from, to);
    /// A backlog row, not in a plan.
    Draft = "DRAFT",
    /// A backlog row set aside.
    Deferred = "DEFERRED",
    /// Removed; final.
    Dropped = "DROPPED",
    /// In the approved plan, unclaimed.
    Planned = "PLANNED",
    /// Claimed by a session.
    Claimed = "CLAIMED",
    /// Being worked.
    Running = "RUNNING",
    /// Reported done, waiting for the Batch to land it.
    ReadyToIntegrate = "READY_TO_INTEGRATE",
    /// Landed; final.
    Completed = "COMPLETED",
    /// Cancelled with its Milestone; final.
    Cancelled = "CANCELLED",
    /// Failed; the fix loop retries it or an operator drops it.
    Failed = "FAILED",
}

status_set! {
    /// The status of a Run.
    RunStatus, KeyKind::Run, |from, to| in_table(RUN_EDGES, from, to);
    /// Admitted, not started.
    Queued = "QUEUED",
    /// Its process runs.
    Running = "RUNNING",
    /// Waiting for an operator answer; holds no process.
    Suspended = "SUSPENDED",
    /// Stopped by a hub stop; recovery has not decided yet.
    Interrupted = "INTERRUPTED",
    /// Finished.
    Completed = "COMPLETED",
    /// Ended with a failure.
    Failed = "FAILED",
    /// Cancelled.
    Cancelled = "CANCELLED",
}

status_set! {
    /// The status of a PlanRevision.
    PlanRevisionStatus, KeyKind::PlanRevision, |from, to| PLAN_REVISION_EDGES.contains(&(from, to));
    /// Submitted, not validated.
    Draft = "DRAFT",
    /// Passed every plan rule.
    Validated = "VALIDATED",
    /// Approved by the sealed plan answer.
    Approved = "APPROVED",
    /// Applied to the Milestone.
    Applied = "APPLIED",
    /// Failed a plan rule.
    Rejected = "REJECTED",
    /// Replaced by a child revision.
    Superseded = "SUPERSEDED",
}

status_set! {
    /// The status of a question. Nothing leaves SEALED: a changed mind is a
    /// new question.
    QuestionStatus, KeyKind::Question, |from, to| QUESTION_EDGES.contains(&(from, to));
    /// Filed, not shown yet.
    Created = "CREATED",
    /// Shown, waiting for an answer.
    Waiting = "WAITING",
    /// Answered; final.
    Sealed = "SEALED",
    /// Withdrawn after a `revise` answer.
    Withdrawn = "WITHDRAWN",
}

/// The PlanRevision edges; the plan flow takes all of them.
const PLAN_REVISION_EDGES: &[(PlanRevisionStatus, PlanRevisionStatus)] = {
    use PlanRevisionStatus::{Applied, Approved, Draft, Rejected, Superseded, Validated};
    &[
        (Draft, Validated),
        (Draft, Rejected),
        (Validated, Approved),
        (Validated, Superseded),
        (Approved, Applied),
        (Approved, Superseded),
        (Applied, Superseded),
    ]
};

/// The question edges; the question flow takes all of them.
const QUESTION_EDGES: &[(QuestionStatus, QuestionStatus)] = {
    use QuestionStatus::{Created, Sealed, Waiting, Withdrawn};
    &[(Created, Waiting), (Waiting, Sealed), (Waiting, Withdrawn)]
};

/// Who takes an edge of an entity that `domain.transition.apply` moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taker {
    /// An operator or agent session may type it; the hub may take it too.
    Session,
    /// A session's request files the Milestone cancel question instead of
    /// moving; the hub takes the edge on its sealed `cancel` answer.
    CancelQuestion,
    /// Only the hub takes it, in the named step.
    Hub(HubStep),
}

const TRACK_EDGES: &[(TrackStatus, TrackStatus, Taker)] =
    &[(TrackStatus::Active, TrackStatus::Retired, Taker::Session)];

const MILESTONE_EDGES: &[(MilestoneStatus, MilestoneStatus, Taker)] = {
    use HubStep::{Acceptance, PlanQuestion, Release, ShipOpen};
    use MilestoneStatus::{Accepted, Active, Cancelled, Planned, Released, Sealed};
    use Taker::{CancelQuestion, Hub, Session};
    &[
        (Planned, Active, Session),
        (Planned, Cancelled, Hub(PlanQuestion)),
        (Active, Cancelled, CancelQuestion),
        (Active, Sealed, Hub(ShipOpen)),
        (Sealed, Accepted, Hub(Acceptance)),
        (Accepted, Released, Hub(Release)),
    ]
};

const BATCH_EDGES: &[(BatchStatus, BatchStatus, Taker)] = {
    use BatchStatus::{
        Active, Cancelled, Completed, Failed, MergedPendingReconciliation, Merging, Planned,
        ReadyToMerge,
    };
    use HubStep::{BatchLoop, MilestoneCancel};
    use Taker::{Hub, Session};
    &[
        (Planned, Active, Session),
        (Planned, Cancelled, Hub(MilestoneCancel)),
        (Active, ReadyToMerge, Hub(BatchLoop)),
        // Its Tasks landed in the repository itself; the merge statuses are
        // for a Batch that a host lands.
        (Active, Completed, Hub(BatchLoop)),
        (Active, Cancelled, Hub(MilestoneCancel)),
        (Active, Failed, Hub(BatchLoop)),
        (ReadyToMerge, Merging, Hub(BatchLoop)),
        (ReadyToMerge, Active, Hub(BatchLoop)),
        (Merging, MergedPendingReconciliation, Hub(BatchLoop)),
        (Merging, ReadyToMerge, Hub(BatchLoop)),
        (Merging, Failed, Hub(BatchLoop)),
        (MergedPendingReconciliation, Completed, Hub(BatchLoop)),
        (MergedPendingReconciliation, Failed, Hub(BatchLoop)),
    ]
};

const TASK_EDGES: &[(TaskStatus, TaskStatus, Taker)] = {
    use HubStep::{BatchLoop, FixLoop, MilestoneCancel, OperatorAnswer, PlanApply};
    use Taker::{Hub, Session};
    use TaskStatus::{
        Cancelled, Claimed, Completed, Deferred, Draft, Dropped, Failed, Planned, ReadyToIntegrate,
        Running,
    };
    &[
        (Draft, Deferred, Hub(PlanApply)),
        (Draft, Dropped, Session),
        (Draft, Planned, Session),
        (Deferred, Draft, Hub(PlanApply)),
        (Deferred, Dropped, Session),
        (Planned, Draft, Session),
        (Planned, Claimed, Session),
        (Planned, Cancelled, Hub(MilestoneCancel)),
        (Claimed, Running, Session),
        (Claimed, Planned, Hub(BatchLoop)),
        (Claimed, Cancelled, Hub(MilestoneCancel)),
        (Running, ReadyToIntegrate, Session),
        (Running, Failed, Hub(BatchLoop)),
        (Running, Cancelled, Hub(MilestoneCancel)),
        (Running, Planned, Hub(BatchLoop)),
        (ReadyToIntegrate, Completed, Hub(BatchLoop)),
        (ReadyToIntegrate, Planned, Hub(BatchLoop)),
        (ReadyToIntegrate, Failed, Hub(BatchLoop)),
        (ReadyToIntegrate, Cancelled, Hub(OperatorAnswer)),
        (Failed, Planned, Hub(FixLoop)),
        (Failed, Dropped, Hub(OperatorAnswer)),
    ]
};

const RUN_EDGES: &[(RunStatus, RunStatus, Taker)] = {
    use HubStep::{Recovery, RunControl, Suspension};
    use RunStatus::{Cancelled, Completed, Failed, Interrupted, Queued, Running, Suspended};
    use Taker::{Hub, Session};
    &[
        (Queued, Running, Session),
        (Queued, Cancelled, Hub(RunControl)),
        (Running, Suspended, Hub(Suspension)),
        (Running, Interrupted, Hub(Recovery)),
        (Running, Completed, Session),
        (Running, Failed, Session),
        (Running, Cancelled, Hub(RunControl)),
        (Suspended, Running, Hub(Suspension)),
        (Suspended, Cancelled, Hub(RunControl)),
        (Suspended, Failed, Hub(Suspension)),
        (Interrupted, Running, Hub(Recovery)),
        (Interrupted, Failed, Hub(Recovery)),
        (Interrupted, Cancelled, Hub(Recovery)),
    ]
};

fn in_table<S: PartialEq>(table: &[(S, S, Taker)], from: S, to: S) -> bool {
    table.iter().any(|(f, t, _)| *f == from && *t == to)
}

/// The hub step that takes an edge no session may type; a refusal names it
/// so the reader knows what moves the entity instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HubStep {
    /// Applying an approved PlanRevision, which moves backlog rows.
    PlanApply,
    /// The plan question, whose `cancel` option cancels a PLANNED
    /// Milestone.
    PlanQuestion,
    /// The Milestone cancel task run on the sealed `cancel` answer.
    MilestoneCancel,
    /// `eawf ship open`, which writes the seal commit.
    ShipOpen,
    /// The landing of the pull request under the configured acceptance
    /// path.
    Acceptance,
    /// The observation of a release tag and its targets.
    Release,
    /// The Batch loop: dispatch, integration, audit and landing.
    BatchLoop,
    /// The fix loop, which retries a FAILED Task inside the approved plan.
    FixLoop,
    /// An operator answer.
    OperatorAnswer,
    /// A Run control request such as `eawf run cancel`.
    RunControl,
    /// The wait of a Run for an operator answer and its end.
    Suspension,
    /// Recovery after a hub stop: an unplanned restart or a drain.
    Recovery,
}

impl HubStep {
    /// Returns the name a refusal carries in `errors[].guard`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::PlanApply => "plan_apply",
            Self::PlanQuestion => "plan_question",
            Self::MilestoneCancel => "milestone_cancel",
            Self::ShipOpen => "ship_open",
            Self::Acceptance => "acceptance",
            Self::Release => "release",
            Self::BatchLoop => "batch_loop",
            Self::FixLoop => "fix_loop",
            Self::OperatorAnswer => "operator_answer",
            Self::RunControl => "run_control",
            Self::Suspension => "suspension",
            Self::Recovery => "recovery",
        }
    }
}

/// Every status of the five entities a [`TransitionRequest`] moves: the
/// closed set of its `to` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    /// Task DRAFT.
    Draft,
    /// Task DEFERRED.
    Deferred,
    /// Task DROPPED.
    Dropped,
    /// Milestone, Batch or Task PLANNED.
    Planned,
    /// Task CLAIMED.
    Claimed,
    /// Task or Run RUNNING.
    Running,
    /// Task READY_TO_INTEGRATE.
    ReadyToIntegrate,
    /// Batch, Task or Run COMPLETED.
    Completed,
    /// Milestone, Batch, Task or Run CANCELLED.
    Cancelled,
    /// Batch, Task or Run FAILED.
    Failed,
    /// Run QUEUED.
    Queued,
    /// Run SUSPENDED.
    Suspended,
    /// Run INTERRUPTED.
    Interrupted,
    /// Track, Milestone or Batch ACTIVE.
    Active,
    /// Batch READY_TO_MERGE.
    ReadyToMerge,
    /// Batch MERGING.
    Merging,
    /// Batch MERGED_PENDING_RECONCILIATION.
    MergedPendingReconciliation,
    /// Milestone SEALED.
    Sealed,
    /// Milestone ACCEPTED.
    Accepted,
    /// Milestone RELEASED.
    Released,
    /// Track RETIRED.
    Retired,
}

impl Status {
    /// Every value, in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::Draft,
        Self::Deferred,
        Self::Dropped,
        Self::Planned,
        Self::Claimed,
        Self::Running,
        Self::ReadyToIntegrate,
        Self::Completed,
        Self::Cancelled,
        Self::Failed,
        Self::Queued,
        Self::Suspended,
        Self::Interrupted,
        Self::Active,
        Self::ReadyToMerge,
        Self::Merging,
        Self::MergedPendingReconciliation,
        Self::Sealed,
        Self::Accepted,
        Self::Released,
        Self::Retired,
    ];

    /// Returns the upper-case name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "DRAFT",
            Self::Deferred => "DEFERRED",
            Self::Dropped => "DROPPED",
            Self::Planned => "PLANNED",
            Self::Claimed => "CLAIMED",
            Self::Running => "RUNNING",
            Self::ReadyToIntegrate => "READY_TO_INTEGRATE",
            Self::Completed => "COMPLETED",
            Self::Cancelled => "CANCELLED",
            Self::Failed => "FAILED",
            Self::Queued => "QUEUED",
            Self::Suspended => "SUSPENDED",
            Self::Interrupted => "INTERRUPTED",
            Self::Active => "ACTIVE",
            Self::ReadyToMerge => "READY_TO_MERGE",
            Self::Merging => "MERGING",
            Self::MergedPendingReconciliation => "MERGED_PENDING_RECONCILIATION",
            Self::Sealed => "SEALED",
            Self::Accepted => "ACCEPTED",
            Self::Released => "RELEASED",
            Self::Retired => "RETIRED",
        }
    }
}

/// The entity a [`TransitionRequest`] moves, by kind and key, such as
/// `{"kind": "task", "key": "ABC-0001"}`. The kind is explicit because a
/// Milestone or Batch key also matches the Task key grammar.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "key",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum EntityRef {
    /// A Track.
    Track(TrackKey),
    /// A Milestone.
    Milestone(MilestoneKey),
    /// A Batch.
    Batch(BatchKey),
    /// A Task.
    Task(TaskKey),
    /// A Run.
    Run(RunKey),
}

/// The request of `domain.transition.apply`: move one entity to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionRequest {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The entity to move.
    pub entity: EntityRef,
    /// The target status; [`check_transition`] judges it against the
    /// entity's current status.
    pub to: Status,
    /// Why the move is asked for, if the sender says.
    pub reason: Option<String>,
    /// The revision of the entity the sender read; a stale one is a
    /// `revision_conflict`.
    pub expected_revision: u64,
    /// The sender's name for this request; a retry with the same key
    /// replays the first answer.
    pub idempotency_key: String,
}

/// The current status of an entity [`check_transition`] judges, typed by the
/// entity's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityStatus {
    /// A Track's status.
    Track(TrackStatus),
    /// A Milestone's status.
    Milestone(MilestoneStatus),
    /// A Batch's status.
    Batch(BatchStatus),
    /// A Task's status.
    Task(TaskStatus),
    /// A Run's status.
    Run(RunStatus),
}

/// Who sends a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// An operator or agent session, through an `edit --to` verb.
    Session,
    /// The hub, in one of its own steps.
    Hub,
}

/// The facts the guards read, gathered by the caller from the state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardContext {
    /// Every Milestone of the Track with its status; read when a Track
    /// retires.
    pub track_milestones: Vec<(MilestoneKey, MilestoneStatus)>,
    /// The status of the Milestone's PlanRevision, `None` when it has none;
    /// read when a Milestone activates.
    pub plan_revision: Option<PlanRevisionStatus>,
}

/// What an accepted transition does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Move the entity to this status.
    Move(EntityStatus),
    /// Move nothing; file the question "Cancel MLS-NNNN?", whose sealed
    /// `cancel` answer lets the hub cancel the ACTIVE Milestone.
    FileCancelQuestion,
}

/// A refused transition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransitionRefusal {
    /// No edge leads from the current status to the requested one, or the
    /// entity has no such status.
    #[error("{entity} has no edge from {from} to {to}")]
    Illegal {
        /// The entity's kind.
        entity: KeyKind,
        /// The current status.
        from: &'static str,
        /// The requested status.
        to: &'static str,
    },
    /// A session typed an edge only the hub takes.
    #[error("{entity} {from} to {to} is taken only by the hub step {}", step.name())]
    HubOnly {
        /// The entity's kind.
        entity: KeyKind,
        /// The current status.
        from: &'static str,
        /// The requested status.
        to: &'static str,
        /// The hub step that takes the edge.
        step: HubStep,
    },
    /// The Track still holds a PLANNED or ACTIVE Milestone.
    #[error("the Track cannot retire while these Milestones are PLANNED or ACTIVE: {}", join_keys(.milestones))]
    MilestonesOpen {
        /// The PLANNED or ACTIVE Milestones of the Track.
        milestones: Vec<MilestoneKey>,
    },
    /// The Milestone's PlanRevision is not APPLIED.
    #[error("the Milestone activates only once its PlanRevision is APPLIED; it is {}", .status.map_or("missing", Lifecycle::as_str))]
    PlanRevisionNotApplied {
        /// The PlanRevision's status, `None` when the Milestone has none.
        status: Option<PlanRevisionStatus>,
    },
}

impl TransitionRefusal {
    /// Returns the refusal code: `illegal_transition` for a pair with no
    /// edge, `transition_guard_failed` otherwise.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Illegal { .. } => ErrorCode::IllegalTransition,
            Self::HubOnly { .. }
            | Self::MilestonesOpen { .. }
            | Self::PlanRevisionNotApplied { .. } => ErrorCode::TransitionGuardFailed,
        }
    }

    /// Returns the name carried in `errors[].guard`: the hub step or the
    /// guard that refused, `None` for a pair with no edge.
    #[must_use]
    pub const fn guard(&self) -> Option<&'static str> {
        match self {
            Self::Illegal { .. } => None,
            Self::HubOnly { step, .. } => Some(step.name()),
            Self::MilestonesOpen { .. } => Some("no_open_milestones"),
            Self::PlanRevisionNotApplied { .. } => Some("plan_revision_applied"),
        }
    }
}

fn join_keys(keys: &[MilestoneKey]) -> String {
    keys.iter()
        .map(MilestoneKey::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Judges a move of an entity from its current status `from` to `to`, sent
/// by `actor`: the edge must exist, a session may take only the edges it
/// may type, and the guards of the edge must pass for any sender.
///
/// # Errors
///
/// Returns [`TransitionRefusal::Illegal`] when no edge leads from `from` to
/// `to`, including a `to` the entity has no status for;
/// [`TransitionRefusal::HubOnly`] when a session sends an edge only the hub
/// takes; [`TransitionRefusal::MilestonesOpen`] when a Track would retire
/// with a PLANNED or ACTIVE Milestone; and
/// [`TransitionRefusal::PlanRevisionNotApplied`] when a Milestone would
/// activate before its PlanRevision is APPLIED.
pub fn check_transition(
    from: EntityStatus,
    to: Status,
    actor: Actor,
    context: &GuardContext,
) -> Result<TransitionOutcome, TransitionRefusal> {
    let routed = match from {
        EntityStatus::Track(from) => match route(TRACK_EDGES, from, to, actor)? {
            Routed::Move(to) => {
                if to == TrackStatus::Retired {
                    no_open_milestones(context)?;
                }
                Routed::Move(EntityStatus::Track(to))
            }
            Routed::FileCancelQuestion => Routed::FileCancelQuestion,
        },
        EntityStatus::Milestone(from) => match route(MILESTONE_EDGES, from, to, actor)? {
            Routed::Move(to) => {
                if to == MilestoneStatus::Active {
                    plan_revision_applied(context)?;
                }
                Routed::Move(EntityStatus::Milestone(to))
            }
            Routed::FileCancelQuestion => Routed::FileCancelQuestion,
        },
        EntityStatus::Batch(from) => route(BATCH_EDGES, from, to, actor)?.map(EntityStatus::Batch),
        EntityStatus::Task(from) => route(TASK_EDGES, from, to, actor)?.map(EntityStatus::Task),
        EntityStatus::Run(from) => route(RUN_EDGES, from, to, actor)?.map(EntityStatus::Run),
    };
    Ok(match routed {
        Routed::Move(status) => TransitionOutcome::Move(status),
        Routed::FileCancelQuestion => TransitionOutcome::FileCancelQuestion,
    })
}

/// An edge found and allowed for its sender, before the guards run.
enum Routed<S> {
    Move(S),
    FileCancelQuestion,
}

impl<S> Routed<S> {
    fn map<T>(self, f: impl FnOnce(S) -> T) -> Routed<T> {
        match self {
            Self::Move(status) => Routed::Move(f(status)),
            Self::FileCancelQuestion => Routed::FileCancelQuestion,
        }
    }
}

/// Finds the edge from `from` to `to` in `edges` and checks that `actor`
/// may take it.
fn route<S: Lifecycle>(
    edges: &[(S, S, Taker)],
    from: S,
    to: Status,
    actor: Actor,
) -> Result<Routed<S>, TransitionRefusal> {
    let edge = S::ALL
        .iter()
        .copied()
        .find(|status| status.as_str() == to.as_str())
        .and_then(|target| {
            edges
                .iter()
                .find(|(f, t, _)| *f == from && *t == target)
                .map(|&(_, target, taker)| (target, taker))
        });
    let Some((target, taker)) = edge else {
        return Err(TransitionRefusal::Illegal {
            entity: S::KIND,
            from: from.as_str(),
            to: to.as_str(),
        });
    };
    match (actor, taker) {
        (Actor::Hub, _) | (Actor::Session, Taker::Session) => Ok(Routed::Move(target)),
        (Actor::Session, Taker::CancelQuestion) => Ok(Routed::FileCancelQuestion),
        (Actor::Session, Taker::Hub(step)) => Err(TransitionRefusal::HubOnly {
            entity: S::KIND,
            from: from.as_str(),
            to: target.as_str(),
            step,
        }),
    }
}

/// Refuses a Track retirement while one of its Milestones is PLANNED or
/// ACTIVE.
fn no_open_milestones(context: &GuardContext) -> Result<(), TransitionRefusal> {
    let open: Vec<MilestoneKey> = context
        .track_milestones
        .iter()
        .filter(|(_, status)| matches!(status, MilestoneStatus::Planned | MilestoneStatus::Active))
        .map(|(key, _)| key.clone())
        .collect();
    if open.is_empty() {
        Ok(())
    } else {
        Err(TransitionRefusal::MilestonesOpen { milestones: open })
    }
}

/// Refuses a Milestone activation until its PlanRevision is APPLIED.
fn plan_revision_applied(context: &GuardContext) -> Result<(), TransitionRefusal> {
    if context.plan_revision == Some(PlanRevisionStatus::Applied) {
        Ok(())
    } else {
        Err(TransitionRefusal::PlanRevisionNotApplied {
            status: context.plan_revision,
        })
    }
}
