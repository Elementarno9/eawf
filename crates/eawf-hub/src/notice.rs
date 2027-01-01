//! The inbox notices the hub files: one `notice` record in the run stream
//! per cause and subject, which the `attention` route answers. A notice
//! filed again for the same cause and subject takes the place of the
//! first, so a pause that lasts files one item, not one per check.

use std::fmt;

use eawf_model::urn::Urn;
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, Notice, Record};

use crate::repo_state::RepoState;

/// The actor of every notice: the hub files them itself.
const HUB_ACTOR: &str = "hub";

/// Why the hub files a notice; its wire name is the notice's `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A Run has waited for admission with no live worker Run.
    AdmissionWaiting,
    /// A provider login is rate limited and admission on it paused, or rate
    /// limits ended every auditor Run of a Batch.
    RateLimited,
    /// A provider login is no longer signed in and admission on it paused.
    LoginExpired,
    /// No provider login can take an audit: each is missing, expired or not
    /// the one the settings name.
    LoginMissing,
    /// The hub restarted and resumed or dispatched Runs again.
    HubRestarted,
    /// A Run of a Batch waits for the operator, as a process of it may be left
    /// or its report cannot be read.
    RunInDoubt,
    /// The Runs an earlier hub left in a repository were not recovered.
    NotRecovered,
    /// The retry of a Task's failed Run could not be written.
    RetryNotWritten,
    /// A Task's retry ended on a second infrastructure failure.
    InfrastructureTwice,
    /// A Task's Run was killed out of memory a second time.
    OomTwice,
    /// The effect of an answer the operator sealed cannot take place.
    EffectNotRun,
    /// A submitted plan has no plan question, as it cannot be applied.
    PlanNotAsked,
    /// No result of the gates of a Task is recorded on its commit; a gate can
    /// have failed before that.
    GatesNotRun,
    /// A ready Task of an ACTIVE Batch gets no worker.
    DispatchWaits,
    /// The proved work of a Task cannot land yet; the hub tries again.
    LandingWaits,
    /// The proved work of a Task does not apply on its Milestone's branch.
    LandingConflict,
    /// What the operator did in a Task's worktree was taken out of it and kept.
    WorkKept,
    /// The audit of a Batch gave no verdict; the hub tries again.
    AuditWaits,
    /// The audit of a Batch gave no verdict and is not tried again by itself.
    AuditHeld,
    /// A Batch whose Tasks are all over cannot be completed.
    BatchHeld,
}

impl Cause {
    /// Returns the wire name, such as `admission_waiting`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AdmissionWaiting => "admission_waiting",
            Self::RateLimited => "rate_limited",
            Self::LoginExpired => "login_expired",
            Self::LoginMissing => "login_missing",
            Self::HubRestarted => "hub_restarted",
            Self::RunInDoubt => "run_in_doubt",
            Self::NotRecovered => "not_recovered",
            Self::RetryNotWritten => "retry_not_written",
            Self::InfrastructureTwice => "infrastructure_twice",
            Self::OomTwice => "oom_twice",
            Self::EffectNotRun => "effect_not_run",
            Self::PlanNotAsked => "plan_not_asked",
            Self::GatesNotRun => "gates_not_run",
            Self::DispatchWaits => "dispatch_waits",
            Self::LandingWaits => "landing_waits",
            Self::LandingConflict => "landing_conflict",
            Self::WorkKept => "work_kept",
            Self::AuditWaits => "audit_waits",
            Self::AuditHeld => "audit_held",
            Self::BatchHeld => "batch_held",
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returns the key of the notice of `cause` about `subject`: the cause
/// alone for a notice about the repository as a whole.
#[must_use]
pub fn key(cause: Cause, subject: Option<&Urn>) -> String {
    match subject {
        Some(subject) => format!("{cause}:{subject}"),
        None => cause.as_str().to_owned(),
    }
}

/// Files the notice of `cause` about `subject` with `text` in the run
/// stream of `state`, in place of any notice of the same cause and
/// subject.
///
/// Returns the record as written, once the index holds it.
///
/// # Errors
///
/// Returns [`StoreError::Busy`] when the writer's queue is full,
/// [`StoreError::WriterStopped`] when the writer ended or the state is
/// read-only, and the store's refusal of the record, such as
/// [`StoreError::RecordTooLarge`] for a text over the record cap.
pub async fn file(
    state: &RepoState,
    cause: Cause,
    subject: Option<Urn>,
    text: String,
) -> Result<Record, StoreError> {
    let notice = Notice {
        key: key(cause, subject.as_ref()),
        code: cause.as_str().to_owned(),
        text,
        subject,
        cleared: false,
    };
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::Notice(notice),
        })?
        .await
}

/// Clears `notice` of `state`, which stands, with `text` for why it holds no
/// longer.
///
/// # Errors
///
/// As [`file`].
pub(crate) async fn clear(
    state: &RepoState,
    notice: Notice,
    text: String,
) -> Result<(), StoreError> {
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::Notice(Notice {
                text,
                cleared: true,
                ..notice
            }),
        })?
        .await
        .map(drop)
}
