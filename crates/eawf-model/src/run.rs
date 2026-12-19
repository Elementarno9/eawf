//! The closed set of Run exit classes with the policy each one triggers,
//! and the Run record: its binding, status, exit class, salvage and retry
//! links, the cause of an interruption and the worktree disposition that
//! recovery decides.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::keys::{JobKey, RunKey, TaskKey};
use crate::status::RunStatus;

/// Why a worker Run ended without a valid report. INTERRUPTED is no exit
/// class: it is the Run status between a hub stop and recovery's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunExitClass {
    /// The Run ended normally without a valid report.
    NoReport,
    /// The worker, its bridge or the provider process exited by itself
    /// with an error or a signal the hub did not send; also an
    /// out-of-memory kill on a platform that reports none.
    Crash,
    /// The Run's scope or job object reports an out-of-memory kill.
    Oom,
    /// The provider stopped the Run at its turn cap.
    TurnCap,
    /// The Run reached its spend or token cap.
    BudgetCap,
    /// The provider gave up retrying the structured report.
    SchemaRetry,
    /// The provider refused the turn on a rate limit.
    RateLimited,
    /// The provider refused the login.
    LoginExpired,
    /// The Run was live when the hub stopped without a drain, and recovery
    /// could not resume it.
    HubRestart,
    /// The worker sent an unknown message kind or field.
    ProtocolViolation,
    /// The worker's `hello` reports another login source than the
    /// configured one.
    AuthMismatch,
    /// An operator cancel, a job cancel or the budget interlock stopped the
    /// Run.
    Cancelled,
}

impl RunExitClass {
    /// Returns what the hub does with a Run that ended with this class.
    #[must_use]
    pub const fn policy(self) -> ExitPolicy {
        match self {
            Self::TurnCap | Self::BudgetCap | Self::SchemaRetry => ExitPolicy::SalvageTurn,
            Self::Crash | Self::Oom | Self::RateLimited | Self::LoginExpired | Self::HubRestart => {
                ExitPolicy::InfrastructureRetry
            }
            Self::ProtocolViolation | Self::AuthMismatch => ExitPolicy::FailNoRetry,
            Self::NoReport => ExitPolicy::FailIntoFixLoop,
            Self::Cancelled => ExitPolicy::EndCancelled,
        }
    }
}

/// What the hub does with a Run that ended with an exit class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExitPolicy {
    /// Resume the provider session for one turn with tools disabled to
    /// collect the report; a valid report continues the Run with
    /// `salvaged: true`, otherwise the Run ends FAILED and its Task enters
    /// the fix loop.
    SalvageTurn,
    /// Retry once as a new Run with `retry_of`, the same binding and the
    /// same worktree, without counting a fix round; a second
    /// infrastructure ending fails the Task's dispatch.
    InfrastructureRetry,
    /// End the Run FAILED with no retry.
    FailNoRetry,
    /// End the Run FAILED; its Task enters the fix loop.
    FailIntoFixLoop,
    /// End the Run CANCELLED with no retry.
    EndCancelled,
}

/// What a Run works for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RunBinding {
    /// A Task of a Batch.
    Task(TaskKey),
    /// A round of a skill job.
    Job(JobKey),
    /// Neither: an unbound helper Run.
    Helper,
}

/// Why a Run is INTERRUPTED.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InterruptCause {
    /// The drain before a hub upgrade checkpointed the Run.
    Drain,
    /// Recovery found the Run live after a hub stop without a drain.
    HubRestart,
}

/// What recovery did with an interrupted Run's worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeDisposition {
    /// The Run can resume, so the worktree stays as it is.
    Keep,
    /// No resumable session: the uncommitted work was saved as a patch and
    /// the worktree reset.
    ResetSaved,
    /// The Run had no worktree.
    #[serde(rename = "none")]
    NoWorktree,
}

/// The record of one Run. It binds to a Task, to a skill job or to
/// neither, never to both, so a parsed record with both keys is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RunRecordWire", into = "RunRecordWire")]
pub struct RunRecord {
    /// The Run's key.
    pub key: RunKey,
    /// What the Run works for; the wire carries it as `task_key` and
    /// `job_key`.
    pub binding: RunBinding,
    /// The Run's status.
    pub status: RunStatus,
    /// Why the Run ended without a valid report; `None` when its report
    /// validated or it has not ended.
    pub exit_class: Option<RunExitClass>,
    /// Whether a salvage turn produced the report; the exit class stays
    /// set.
    pub salvaged: bool,
    /// The Run this one retries.
    pub retry_of: Option<RunKey>,
    /// Why the Run was interrupted, once it was.
    pub interrupted_cause: Option<InterruptCause>,
    /// What recovery did with the worktree, once it decided.
    pub worktree_disposition: Option<WorktreeDisposition>,
}

/// The wire form of [`RunRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunRecordWire {
    key: RunKey,
    task_key: Option<TaskKey>,
    job_key: Option<JobKey>,
    status: RunStatus,
    exit_class: Option<RunExitClass>,
    salvaged: bool,
    retry_of: Option<RunKey>,
    interrupted_cause: Option<InterruptCause>,
    worktree_disposition: Option<WorktreeDisposition>,
}

/// A Run record bound to both a Task and a skill job.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Run {run} binds to Task {task} and to job {job}; a Run binds to one at most")]
pub struct RunBindingConflict {
    /// The Run's key.
    pub run: RunKey,
    /// The `task_key` it carries.
    pub task: TaskKey,
    /// The `job_key` it carries.
    pub job: JobKey,
}

impl TryFrom<RunRecordWire> for RunRecord {
    type Error = RunBindingConflict;

    fn try_from(wire: RunRecordWire) -> Result<Self, Self::Error> {
        let binding = match (wire.task_key, wire.job_key) {
            (Some(task), Some(job)) => {
                return Err(RunBindingConflict {
                    run: wire.key,
                    task,
                    job,
                });
            }
            (Some(task), None) => RunBinding::Task(task),
            (None, Some(job)) => RunBinding::Job(job),
            (None, None) => RunBinding::Helper,
        };
        Ok(Self {
            key: wire.key,
            binding,
            status: wire.status,
            exit_class: wire.exit_class,
            salvaged: wire.salvaged,
            retry_of: wire.retry_of,
            interrupted_cause: wire.interrupted_cause,
            worktree_disposition: wire.worktree_disposition,
        })
    }
}

impl From<RunRecord> for RunRecordWire {
    fn from(record: RunRecord) -> Self {
        let (task_key, job_key) = match record.binding {
            RunBinding::Task(task) => (Some(task), None),
            RunBinding::Job(job) => (None, Some(job)),
            RunBinding::Helper => (None, None),
        };
        Self {
            key: record.key,
            task_key,
            job_key,
            status: record.status,
            exit_class: record.exit_class,
            salvaged: record.salvaged,
            retry_of: record.retry_of,
            interrupted_cause: record.interrupted_cause,
            worktree_disposition: record.worktree_disposition,
        }
    }
}
