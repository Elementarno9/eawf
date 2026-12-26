//! The requests and results of the runtime operations that dispatch and
//! steer worker Runs and read their queue, spend ceiling, stalls and usage:
//! `runtime.task.dispatch`, `runtime.run.control.request`,
//! `runtime.dispatch.queue.read`, `runtime.spend.ceiling.read`,
//! `runtime.run.stalls.read` and `runtime.run.usage.read`; and of
//! `conformance.certify`, which certifies the installed runtime.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::keys::{RunKey, TaskKey};
use crate::seal::UtcTimestamp;
use crate::status::RunStatus;

/// The parameters of `runtime.task.dispatch`: start a worker Run for one
/// Task. The route, the provider and the Run's limits come from the
/// routing table and the Task's effort cap, not from the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskDispatchParams {
    /// The absolute working directory of the client; selects the
    /// repository.
    pub cwd: PathBuf,
    /// The Task to dispatch.
    pub task: TaskKey,
    /// The key that makes a repeated request a replay.
    pub idempotency_key: String,
}

/// The answer of `runtime.task.dispatch`: the Run the hub created, or a
/// fall-back to the operator's own session, never both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "TaskDispatchAnswerWire", into = "TaskDispatchAnswerWire")]
pub struct TaskDispatchAnswer {
    /// The dispatched Task.
    pub task: TaskKey,
    /// Who drives the Task; the wire carries it as `run` and
    /// `driver_fallback`.
    pub dispatch: Dispatch,
    /// Whether this answer replays an earlier request with the same key.
    pub replayed: bool,
}

/// Who drives a dispatched Task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// A hub worker Run, queued for admission or running.
    Run(RunKey),
    /// The operator's own session, because no worker can take the Task.
    Session(DriverFallback),
}

/// The wire form of [`TaskDispatchAnswer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskDispatchAnswerWire {
    task: TaskKey,
    run: Option<RunKey>,
    driver_fallback: Option<DriverFallback>,
    replayed: bool,
}

/// The fall-back of a dispatch to the operator's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DriverFallback {
    /// The driver that takes the Task instead of a worker.
    pub driver: FallbackDriver,
    /// Why no worker takes it.
    pub cause: SessionFallbackCause,
}

/// The driver a dispatch falls back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FallbackDriver {
    /// The operator's own host session drives the Batch.
    Session,
}

/// Why a dispatch falls back to the operator's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionFallbackCause {
    /// `accounts.claude.auth` is unset and no other provider of the route
    /// has a login and a certified runtime.
    LoginUnset,
    /// `accounts.claude.auth` is `none`: the operator runs Claude Tasks in
    /// their own session.
    LoginNone,
    /// No provider of the route has a certified worker runtime on this
    /// machine.
    Unavailable,
}

/// A dispatch answer with both a Run and a fall-back, or neither.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the dispatch of {task} must carry exactly one of run and driver_fallback")]
pub struct DispatchDriverConflict {
    /// The dispatched Task.
    pub task: TaskKey,
}

impl TryFrom<TaskDispatchAnswerWire> for TaskDispatchAnswer {
    type Error = DispatchDriverConflict;

    fn try_from(wire: TaskDispatchAnswerWire) -> Result<Self, Self::Error> {
        let dispatch = match (wire.run, wire.driver_fallback) {
            (Some(run), None) => Dispatch::Run(run),
            (None, Some(fallback)) => Dispatch::Session(fallback),
            (Some(_), Some(_)) | (None, None) => {
                return Err(DispatchDriverConflict { task: wire.task });
            }
        };
        Ok(Self {
            task: wire.task,
            dispatch,
            replayed: wire.replayed,
        })
    }
}

impl From<TaskDispatchAnswer> for TaskDispatchAnswerWire {
    fn from(answer: TaskDispatchAnswer) -> Self {
        let (run, driver_fallback) = match answer.dispatch {
            Dispatch::Run(run) => (Some(run), None),
            Dispatch::Session(fallback) => (None, Some(fallback)),
        };
        Self {
            task: answer.task,
            run,
            driver_fallback,
            replayed: answer.replayed,
        }
    }
}

/// The parameters of `runtime.run.control.request`: steer, interrupt or
/// cancel one live worker Run. Only a steer carries text, so a parsed
/// request with text and another control is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RunControlParamsWire", into = "RunControlParamsWire")]
pub struct RunControlParams {
    /// The absolute working directory of the client; selects the
    /// repository.
    pub cwd: PathBuf,
    /// The Run to control.
    pub run: RunKey,
    /// The control; the wire carries it as `control` and `text`.
    pub control: RunControl,
    /// The key that makes a repeated request a replay.
    pub idempotency_key: String,
}

/// A control sent to a live Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunControl {
    /// Adds a message after the current turn.
    Steer {
        /// The message; `None` sends the hub's own nudge.
        text: Option<String>,
    },
    /// Stops the current turn; the Run stays live.
    Interrupt,
    /// Stops the Run.
    Cancel,
}

impl RunControl {
    /// Returns the control's kind.
    #[must_use]
    pub const fn kind(&self) -> RunControlKind {
        match self {
            Self::Steer { .. } => RunControlKind::Steer,
            Self::Interrupt => RunControlKind::Interrupt,
            Self::Cancel => RunControlKind::Cancel,
        }
    }
}

/// The kind of a control sent to a Run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunControlKind {
    /// A steer message.
    Steer,
    /// An interrupt of the current turn.
    Interrupt,
    /// A cancel of the Run.
    Cancel,
}

/// The wire form of [`RunControlParams`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunControlParamsWire {
    cwd: PathBuf,
    run: RunKey,
    control: RunControlKind,
    text: Option<String>,
    idempotency_key: String,
}

/// A control request with text for a control other than a steer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("text comes only with control steer, not {control:?}")]
pub struct TextWithoutSteer {
    /// The request's control.
    pub control: RunControlKind,
}

impl TryFrom<RunControlParamsWire> for RunControlParams {
    type Error = TextWithoutSteer;

    fn try_from(wire: RunControlParamsWire) -> Result<Self, Self::Error> {
        let control = match (wire.control, wire.text) {
            (RunControlKind::Steer, text) => RunControl::Steer { text },
            (control, Some(_)) => return Err(TextWithoutSteer { control }),
            (RunControlKind::Interrupt, None) => RunControl::Interrupt,
            (RunControlKind::Cancel, None) => RunControl::Cancel,
        };
        Ok(Self {
            cwd: wire.cwd,
            run: wire.run,
            control,
            idempotency_key: wire.idempotency_key,
        })
    }
}

impl From<RunControlParams> for RunControlParamsWire {
    fn from(params: RunControlParams) -> Self {
        let control = params.control.kind();
        let text = match params.control {
            RunControl::Steer { text } => text,
            RunControl::Interrupt | RunControl::Cancel => None,
        };
        Self {
            cwd: params.cwd,
            run: params.run,
            control,
            text,
            idempotency_key: params.idempotency_key,
        }
    }
}

/// The answer of `runtime.run.control.request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunControlAnswer {
    /// The controlled Run.
    pub run: RunKey,
    /// The control sent.
    pub control: RunControlKind,
    /// The Run's status after the control.
    pub status: RunStatus,
    /// Whether this answer replays an earlier request with the same key.
    pub replayed: bool,
}

/// The parameters of `runtime.dispatch.queue.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchQueueRead {
    /// The absolute working directory of the client; selects the
    /// repository whose Runs are listed.
    pub cwd: PathBuf,
}

/// The answer of `runtime.dispatch.queue.read`: the repository's worker
/// Runs that have not ended, and the hub's admission reading they wait on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchQueueView {
    /// Every queued or live worker Run, in key order.
    pub runs: Vec<QueuedRun>,
    /// The admission reading of the hub, shared by every repository.
    pub admission: AdmissionReading,
    /// When the hub answered.
    pub read_at: UtcTimestamp,
}

/// One worker Run of a [`DispatchQueueView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueuedRun {
    /// The Run.
    pub run: RunKey,
    /// The Task it works; `None` for a Run not bound to a Task.
    pub task: Option<TaskKey>,
    /// Its status: queued, running or suspended.
    pub status: RunStatus,
    /// What a queued Run waits for; `None` once it is admitted.
    pub waiting: Option<AdmissionWait>,
    /// The memory admission reserves for it, in MB.
    pub estimate_mb: u64,
    /// When it was queued.
    pub queued_at: UtcTimestamp,
}

/// What a queued Run waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionWait {
    /// Available memory, less the reserve and the reviewer slot, is below
    /// its estimate.
    Memory,
    /// `hub.max_runs` worker Runs are live.
    MaxRuns,
    /// A reviewer Run waits for the one reviewer slot.
    ReviewerSlot,
    /// Admission on its login is paused by a rate limit or an expired
    /// login.
    LoginPaused,
    /// In-flight tokens passed `budget.inflight_tokens`.
    BudgetInterlock,
}

/// The reading admission decides on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdmissionReading {
    /// `hub.max_runs`.
    pub max_runs: u32,
    /// The live worker Runs of every repository.
    pub live_runs: u32,
    /// The available memory, in MB; `None` when the platform gave no
    /// reading.
    pub available_mb: Option<u64>,
    /// The memory kept free of Runs, in MB.
    pub reserve_mb: u64,
    /// The memory kept for the reviewer slot, in MB.
    pub reviewer_slot_mb: u64,
}

/// The parameters of `runtime.spend.ceiling.read`. The ceiling is a user
/// setting over every live Run of the hub, so the read names no
/// repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CeilingReadParams {}

/// The answer of `runtime.spend.ceiling.read`: the budget interlock's
/// ceiling beside what the live Runs have spent against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CostCeilingView {
    /// `budget.inflight_tokens`.
    pub ceiling_tokens: u64,
    /// The tokens the live worker Runs have spent, by the hub's tally.
    pub inflight_tokens: u64,
    /// The live worker Runs.
    pub live_runs: u32,
    /// When the hub answered.
    pub read_at: UtcTimestamp,
}

/// The parameters of `runtime.run.stalls.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStallsRead {
    /// The absolute working directory of the client; selects the
    /// repository whose Runs are listed.
    pub cwd: PathBuf,
}

/// The answer of `runtime.run.stalls.read`: every live Run that has sent
/// no event for its provider's stall time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStallsAnswer {
    /// One entry per stalled Run, in key order.
    pub stalls: Vec<RunStall>,
    /// When the hub answered, from which a reader ages each stall.
    pub read_at: UtcTimestamp,
}

/// One standing stall.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStall {
    /// The stalled Run.
    pub run: RunKey,
    /// The Task it works; `None` for a Run not bound to a Task.
    pub task: Option<TaskKey>,
    /// When its last event arrived.
    pub since: UtcTimestamp,
}

/// The parameters of `runtime.run.usage.read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUsageReadParams {
    /// The absolute working directory of the client; selects the
    /// repository.
    pub cwd: PathBuf,
    /// The Run to read.
    pub run: RunKey,
}

/// The answer of `runtime.run.usage.read`: one Run's tokens by kind,
/// summed over its usage records, and the cap it runs under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUsageView {
    /// The Run.
    pub run: RunKey,
    /// Input tokens read without the cache.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Input tokens read from the cache.
    pub cache_read_tokens: u64,
    /// Tokens written to the five-minute cache.
    pub cache_write_5m_tokens: u64,
    /// Tokens written to the one-hour cache.
    pub cache_write_1h_tokens: u64,
    /// Cache writes whose provider names no lifetime.
    pub cache_write_unclassed_tokens: u64,
    /// Reasoning tokens a provider counts apart from output.
    pub reasoning_tokens: u64,
    /// The least trusted quality among the Run's usage records; `None`
    /// when it has none.
    pub quality: Option<UsageQuality>,
    /// The Run's token cap; `None` for a Run without one, such as a host
    /// session.
    pub cap_tokens: Option<u64>,
}

/// How far a usage reading is trusted, most trusted first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageQuality {
    /// Read from the provider's receipt.
    Measured,
    /// Computed from measured readings.
    Derived,
    /// Estimated without a reading.
    Estimated,
    /// No reading could be had.
    Unavailable,
}

/// The parameters of `conformance.certify`: probe the installed runtime
/// once and record its version as certified when every check passes. The
/// certification is the machine's, so the request names no repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CertificationRequest {
    /// The runtime to probe.
    pub runtime: CertifiedRuntime,
    /// The key of the request; a probe is never replayed.
    pub idempotency_key: String,
}

/// A runtime the certifier probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum CertifiedRuntime {
    /// Claude Code, driven as `claude -p` by the `cli` driver.
    #[serde(rename = "claude-code")]
    ClaudeCode,
}

/// The answer of `conformance.certify`: what one probe of the installed
/// runtime found and whether its version is now certified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CertifyStageResult {
    /// The runtime probed.
    pub runtime: CertifiedRuntime,
    /// The version the program printed, such as `2.1.355`; empty when it
    /// printed none.
    pub version: String,
    /// The probed program, its links resolved.
    pub program: PathBuf,
    /// Whether the version is certified now.
    pub outcome: CertifyOutcome,
    /// Each failed check, in probe order; empty when the probe passed.
    pub failures: Vec<ProbeFailure>,
    /// When the probe ran.
    pub probed_at: UtcTimestamp,
}

/// The outcome of one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CertifyOutcome {
    /// Every check passed; the version is certified.
    Passed,
    /// A check failed; the version is not certified.
    Failed,
}

/// One failed check of a probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProbeFailure {
    /// The check that failed.
    pub check: ProbeCheck,
    /// What the program gave instead.
    pub detail: String,
}

/// A check of a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeCheck {
    /// `--version` printed a version.
    Version,
    /// `--help` lists every flag of the driver's argument vector.
    HelpFlags,
    /// `auth status` names a plan login.
    Login,
    /// One turn on the driver's argument vector succeeded on the plan
    /// login with no key source.
    Turn,
}
