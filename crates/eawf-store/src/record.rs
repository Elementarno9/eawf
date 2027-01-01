//! The log record envelope, the closed set of record kinds with one typed
//! payload each, and the record id.
//!
//! A line is read in two steps: the envelope with `data` kept as JSON, then
//! `data` with the closed type its `kind` selects. Both steps run through
//! `Fields`, which keeps the path of the field a refusal is about, so an
//! error names `data.path` rather than only the cause.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use eawf_layout::Instance;
use eawf_model::domain::AppendKind;
use eawf_model::finding::Finding;
use eawf_model::keys::{
    BatchKey, CriterionKey, Digest, JobKey, MilestoneKey, PlanRevisionKey, ProjectCode, RunKey,
    TaskKey, TrackKey,
};
use eawf_model::plan::{EvidenceKind, PlanRevisionProposal};
use eawf_model::question::{Question, QuestionSet};
pub use eawf_model::rows::ObjectId;
use eawf_model::rows::{BatchRow, BlobRef, MilestoneRow, StoredMilestoneStatus, TaskRow, TrackRow};
use eawf_model::run::{RunExitClass, RunRecord, WorktreeDisposition};
use eawf_model::seal::{FormError, Version};
use eawf_model::status::{BatchStatus, PlanRevisionStatus, RunStatus, TaskStatus, TrackStatus};
use eawf_model::urn::Urn;
use eawf_model::worker::AgentReport;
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

/// `run.status`: a Run moved to a status; a `run` record. Every field after
/// `request` is absent rather than null or false when unset, so a line
/// written before those fields existed reads and writes back unchanged.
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
    /// Why the Run moved: `hub_restart` or `drain` on INTERRUPTED,
    /// `resume` on the return to RUNNING.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<RunStatusCause>,
    /// Why the Run ended without a valid report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_class: Option<RunExitClass>,
    /// Whether a salvage turn produced the report.
    #[serde(default, skip_serializing_if = "is_false")]
    pub salvaged: bool,
    /// What ended a host session Run other than its own end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<EndedBy>,
    /// What recovery did with the Run's worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_disposition: Option<WorktreeDisposition>,
    /// The tier 0 calls of a worker Run by class, on its terminal record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier0: Option<BTreeMap<String, u32>>,
}

impl RunStatusSet {
    /// Returns the record of `run` moving to `status` with no cause, exit
    /// class, salvage, ending, disposition or tier 0 counts.
    #[must_use]
    pub const fn moved(run: RunKey, status: RunStatus, request: Option<RequestStamp>) -> Self {
        Self {
            run,
            status,
            request,
            cause: None,
            exit_class: None,
            salvaged: false,
            ended_by: None,
            worktree_disposition: None,
            tier0: None,
        }
    }
}

// serde passes the field by reference.
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Why a Run moved, on its `run.status` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatusCause {
    /// The hub stopped without a drain while the Run was live.
    HubRestart,
    /// The drain before a hub upgrade checkpointed the Run.
    Drain,
    /// Recovery resumed the Run.
    Resume,
}

/// What ended a Run from outside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EndedBy {
    /// The session expiry sweep ended a silent host session.
    Expiry,
}

/// Whether a Run is a host session or a worker the hub started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// A session of a host harness.
    Host,
    /// A worker process the hub launched.
    Worker,
}

/// A model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// Claude.
    Claude,
    /// Codex.
    Codex,
}

/// The host harness of a host session Run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    /// Claude Code.
    ClaudeCode,
    /// The Codex command line.
    Codex,
}

/// The activity a Run's typed contract names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// `research`.
    Research,
    /// `plan`.
    Plan,
    /// `design`.
    Design,
    /// `implement`.
    Implement,
    /// `test`.
    Test,
    /// `review`.
    Review,
    /// `integrate`.
    Integrate,
    /// `commit`.
    Commit,
    /// `release`.
    Release,
    /// `deploy`.
    Deploy,
    /// `operate`.
    Operate,
    /// No activity.
    None,
}

/// How a Claude worker runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    /// The Agent SDK worker.
    Sdk,
    /// `claude -p`.
    Cli,
}

/// The kind of login a provider's Runs use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoginAuth {
    /// The plan login.
    Subscription,
    /// An API key.
    ApiKey,
}

/// Why a Run launched on another provider than its configured route's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LaunchFallback {
    /// The configured provider's login is not chosen yet.
    LoginUnset,
    /// The operator chose no workers for the configured provider.
    LoginNone,
    /// The configured provider's login is paused for a rate limit.
    RateLimited,
    /// The configured provider's worker cannot start on this machine.
    Unavailable,
    /// The configured provider's login lacks the entitlement.
    Entitlement,
}

/// `run.open`: a Run began; the first record of every Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunOpen {
    /// The Run.
    pub run: RunKey,
    /// A host session or a worker.
    pub kind: RunKind,
    /// The Run's provider.
    pub provider: Provider,
    /// The harness of a host Run; null for a worker.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub harness: Option<Harness>,
    /// The provider's session id.
    pub session_ref: String,
    /// The Task the Run works for.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub task_key: Option<TaskKey>,
    /// The skill job the Run works for.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub job_key: Option<JobKey>,
    /// The Run that spawned this one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub parent_run: Option<RunKey>,
    /// The failed Run this one dispatches again.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub retry_of: Option<RunKey>,
    /// The activity of the Run's contract.
    pub activity: Activity,
    /// A host Run's rules projection digest; absent on a worker Run,
    /// whose `run.launch` carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_digest: Option<Digest>,
    /// The memory entries a host Run was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_ids: Option<Vec<String>>,
    /// The digest of those entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_digest: Option<Digest>,
    /// Their size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
}

/// `run.launch`: the route and projection the hub resolved for a worker
/// Run at dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunLaunch {
    /// The Run.
    pub run: RunKey,
    /// The `routing.routes` selector that matched the Run, such as
    /// `implement@XS`; a fall-back keeps the selector it fell back from.
    pub selector: String,
    /// The provider routed to.
    pub provider: Provider,
    /// The Claude driver; null for Codex.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub driver: Option<Driver>,
    /// The model requested.
    pub model: String,
    /// The effort requested, in the provider's words.
    pub effort_requested: String,
    /// The agentic turn cap; null where the provider has none.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub max_turns: Option<u32>,
    /// Why the Run left its configured route; null when it launched as
    /// configured.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub fallback: Option<LaunchFallback>,
    /// The login kind the Run uses.
    pub auth: LoginAuth,
    /// The digest of the rules projection.
    pub rules_digest: Digest,
    /// Its size in bytes.
    pub rules_bytes: u64,
    /// The memory entries projected.
    pub memory_ids: Vec<String>,
    /// The digest of those entries.
    pub memory_digest: Digest,
    /// Their size in bytes.
    pub memory_bytes: u64,
    /// The digest of the Run's jail policy.
    pub policy_digest: Digest,
}

/// The phases a worker Run passes before its first event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunPhaseName {
    /// The scheduler admitted it.
    Admitted,
    /// Its process started.
    Spawned,
    /// It sent `hello`.
    Hello,
    /// It sent its first event.
    FirstEvent,
}

/// How long the provider keeps the prompt cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum CacheTtl {
    /// Five minutes.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// One hour.
    #[serde(rename = "1h")]
    OneHour,
}

/// What a worker's `hello` reports it applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerHello {
    /// The model the provider runs.
    pub model_applied: String,
    /// The effort the provider runs, where it reports one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub effort_applied: Option<String>,
    /// The Agent SDK version; null for a driver without one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub sdk_version: Option<String>,
    /// The provider program's version, where it reports one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub cli_version: Option<String>,
    /// Where the provider took its login from.
    pub auth_source: String,
    /// The prompt cache lifetime, where the provider reports one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub cache_ttl: Option<CacheTtl>,
}

/// `run.phase`: a worker Run reached a phase before its first event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunPhase {
    /// The Run.
    pub run: RunKey,
    /// The phase reached.
    pub phase: RunPhaseName,
    /// The hello's values on phase `hello`; null on every other phase.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub hello: Option<WorkerHello>,
}

/// `run.session`: the provider session a Run resumes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunSession {
    /// The Run.
    pub run: RunKey,
    /// The Claude `sessionId` or the Codex `thread.id`.
    pub provider_session: String,
}

/// `run.report`: the report a worker Run ended with, as the hub read it
/// from the worker's `report` message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunReport {
    /// The Run.
    pub run: RunKey,
    /// Its report.
    pub report: AgentReport,
}

/// `run.checkpoint`: where a drain stopped a live worker Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCheckpoint {
    /// The Run.
    pub run: RunKey,
    /// The Claude `sessionId` or the Codex `thread.id`.
    pub provider_session: String,
    /// The provider's id of the last turn that ended.
    pub last_turn: String,
    /// The HEAD of the Run's worktree; null for a Run without one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub worktree_head: Option<ObjectId>,
    /// Whether the worktree held uncommitted changes.
    pub dirty: bool,
}

/// An agent report's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Every criterion met.
    Pass,
    /// Met with follow-ups.
    PassWithFollowups,
    /// Not met.
    Fail,
    /// Cannot proceed.
    Blocked,
}

/// The Batch loop steps the journal records, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BatchStepName {
    /// A Task's Run was dispatched.
    Dispatched,
    /// The Run reported.
    Reported,
    /// The hub committed the Run's work.
    Committed,
    /// The gates ran.
    Gated,
    /// The Batch was audited.
    Audited,
    /// The Batch landed.
    Landed,
}

/// `ref` of a `dispatched` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchedRef {
    /// The Run's provider session.
    pub provider_session: String,
    /// The commit the Task's worktree was at before the worker started;
    /// absent on a line written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<ObjectId>,
    /// Whether an earlier Run had left work then that no commit has: changes
    /// in the worktree on a path the Task may write, or a saved patch with
    /// one; also when nobody could tell. Absent when there was none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_changes: bool,
}

/// `ref` of a `reported` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportedRef {
    /// The report's verdict.
    pub verdict: Verdict,
}

/// `ref` of a `committed` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommittedRef {
    /// The commit.
    pub sha: ObjectId,
    /// Its tree.
    pub tree: ObjectId,
}

/// `ref` of a `gated` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GatedRef {
    /// The commit the gates ran on; absent on a line written before this
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<ObjectId>,
    /// Whether every gate passed.
    pub passed: bool,
    /// The ids of the gates that failed, in declared order; absent when none
    /// did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

/// `ref` of an `audited` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditedRef {
    /// The auditor Run whose report was judged.
    pub audit_run: RunKey,
    /// The hub's verdict: `pass` or `fail`.
    pub verdict: Verdict,
    /// The round of the audit, from 1.
    pub round: u32,
    /// The commit that was audited.
    pub commit: ObjectId,
    /// The gates that failed on that commit, in the order of the Batch's
    /// Tasks; the last ones are left out when the line would get too long.
    pub failed: Vec<FailedGate>,
}

/// A gate that failed in an audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FailedGate {
    /// The Task that declares the gate.
    pub task: TaskKey,
    /// The gate's id in that Task.
    pub gate: String,
}

/// `ref` of a `landed` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LandedRef {
    /// The commit of the Milestone branch the Task's work is in.
    pub sha: ObjectId,
    /// The commit of the Task branch that landed.
    pub source: ObjectId,
    /// Where the Milestone branch was before the landing.
    pub onto: ObjectId,
}

/// A completed Batch step with the reference its name calls for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStepDone {
    /// `dispatched`.
    Dispatched(DispatchedRef),
    /// `reported`.
    Reported(ReportedRef),
    /// `committed`.
    Committed(CommittedRef),
    /// `gated`.
    Gated(GatedRef),
    /// `audited`.
    Audited(AuditedRef),
    /// `landed`.
    Landed(LandedRef),
}

/// `batch.step`: one step of a Batch loop completed. The step's name and
/// its `ref` are read together, so a `ref` of another step is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "BatchStepWire", into = "BatchStepWire")]
pub struct BatchStep {
    /// The Batch.
    pub batch: BatchKey,
    /// The Task; `None` for a Batch-wide step.
    pub task: Option<TaskKey>,
    /// The Run the step belongs to.
    pub run: Option<RunKey>,
    /// The step and its reference.
    pub step: BatchStepDone,
    /// When the step completed.
    pub at: UtcMillis,
}

/// The `ref` of a step as the wire carries it; the shapes are told apart
/// by their fields, the two-field shapes tried first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum StepRef {
    Committed(CommittedRef),
    Audited(AuditedRef),
    Dispatched(DispatchedRef),
    Reported(ReportedRef),
    Gated(GatedRef),
    Landed(LandedRef),
}

/// The wire form of [`BatchStep`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BatchStepWire {
    batch: BatchKey,
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    task: Option<TaskKey>,
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    run: Option<RunKey>,
    step: BatchStepName,
    #[serde(rename = "ref")]
    step_ref: StepRef,
    at: UtcMillis,
}

/// A `batch.step` whose `ref` is not the shape its `step` calls for.
#[derive(Debug, thiserror::Error)]
#[error("a {step:?} step carries the ref of another step")]
struct StepRefMismatch {
    step: BatchStepName,
}

impl TryFrom<BatchStepWire> for BatchStep {
    type Error = StepRefMismatch;

    fn try_from(wire: BatchStepWire) -> Result<Self, Self::Error> {
        let step = match (wire.step, wire.step_ref) {
            (BatchStepName::Dispatched, StepRef::Dispatched(r)) => BatchStepDone::Dispatched(r),
            (BatchStepName::Reported, StepRef::Reported(r)) => BatchStepDone::Reported(r),
            (BatchStepName::Committed, StepRef::Committed(r)) => BatchStepDone::Committed(r),
            (BatchStepName::Gated, StepRef::Gated(r)) => BatchStepDone::Gated(r),
            (BatchStepName::Audited, StepRef::Audited(r)) => BatchStepDone::Audited(r),
            (BatchStepName::Landed, StepRef::Landed(r)) => BatchStepDone::Landed(r),
            (step, _) => return Err(StepRefMismatch { step }),
        };
        Ok(Self {
            batch: wire.batch,
            task: wire.task,
            run: wire.run,
            step,
            at: wire.at,
        })
    }
}

impl From<BatchStep> for BatchStepWire {
    fn from(record: BatchStep) -> Self {
        let (step, step_ref) = match record.step {
            BatchStepDone::Dispatched(r) => (BatchStepName::Dispatched, StepRef::Dispatched(r)),
            BatchStepDone::Reported(r) => (BatchStepName::Reported, StepRef::Reported(r)),
            BatchStepDone::Committed(r) => (BatchStepName::Committed, StepRef::Committed(r)),
            BatchStepDone::Gated(r) => (BatchStepName::Gated, StepRef::Gated(r)),
            BatchStepDone::Audited(r) => (BatchStepName::Audited, StepRef::Audited(r)),
            BatchStepDone::Landed(r) => (BatchStepName::Landed, StepRef::Landed(r)),
        };
        Self {
            batch: record.batch,
            task: record.task,
            run: record.run,
            step,
            step_ref,
            at: record.at,
        }
    }
}

/// Why admission on a login paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PauseCause {
    /// The provider refused a turn on a rate limit.
    RateLimited,
    /// The provider refused the login.
    LoginExpired,
}

/// `login.paused`: admission on a login stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoginPaused {
    /// The login's provider.
    pub provider: Provider,
    /// The login's kind.
    pub auth: LoginAuth,
    /// When admission resumes; null for a pause that waits for an answer.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub until: Option<UtcMillis>,
    /// Why it paused.
    pub cause: PauseCause,
}

/// Where a usage reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// The provider's own receipt for the turn.
    ProviderReceipt,
    /// The provider's transcript file.
    ProviderTranscript,
}

/// How far a usage reading can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageQuality {
    /// Read as the provider counted it.
    Measured,
    /// Computed from measured values.
    Derived,
    /// Estimated without a count.
    Estimated,
    /// No reading could be taken.
    Unavailable,
}

/// `usage`: one token reading of a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// The Run.
    pub run: RunKey,
    /// The lane the tokens were spent in.
    pub lane: String,
    /// The model that spent them.
    pub model: String,
    /// Input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Tokens read from the prompt cache.
    pub cache_read_tokens: u64,
    /// Tokens written to the five-minute cache.
    pub cache_write_5m_tokens: u64,
    /// Tokens written to the one-hour cache.
    pub cache_write_1h_tokens: u64,
    /// Cache writes that name no class, as Codex reports them.
    pub cache_write_unclassed_tokens: u64,
    /// Reasoning tokens.
    pub reasoning_tokens: u64,
    /// Where the reading came from.
    pub usage_source: UsageSource,
    /// Whether the counts are totals so far rather than one turn's.
    pub is_cumulative: bool,
    /// How far the reading can be trusted.
    pub quality: UsageQuality,
}

/// A provider's rate-limit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitStatus {
    /// Under the limit.
    Allowed,
    /// Near the limit.
    Warning,
    /// Over the limit; turns are refused.
    Rejected,
}

/// `rate_limit`: a rate-limit reading a worker relayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    /// The Run that relayed it.
    pub run: RunKey,
    /// The provider.
    pub provider: Provider,
    /// The provider's name of the window, such as `primary`.
    pub window: String,
    /// The share of the window used, where the provider reports it.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub used_percent: Option<u8>,
    /// The state, where the provider reports one.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub status: Option<RateLimitStatus>,
    /// When the window resets, where the provider reports it.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub resets_at: Option<UtcMillis>,
}

/// `run.stall`: a Run sent no event for a while.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStall {
    /// The Run.
    pub run: RunKey,
    /// When the silence began.
    pub started_at: UtcMillis,
    /// When it ended.
    pub ended_at: UtcMillis,
    /// Its length in milliseconds.
    pub gap_ms: u64,
}

/// How far a Run's spend has gone against its cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetLevel {
    /// Past the warning share of the cap.
    Warning,
    /// At or past the cap.
    Exhausted,
}

/// `budget.crossing`: a Run's tokens crossed a budget level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BudgetCrossing {
    /// The Run.
    pub run: RunKey,
    /// The level crossed.
    pub level: BudgetLevel,
    /// The cap in tokens.
    pub cap: u64,
    /// The tokens spent.
    pub spent: u64,
}

/// The side that reported a Run error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorSide {
    /// The worker process.
    Worker,
    /// The provider.
    Provider,
    /// The hub.
    Hub,
    /// The host harness.
    Host,
}

/// `run.error`: an error a Run met.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunError {
    /// The Run.
    pub run: RunKey,
    /// The error's code.
    pub code: String,
    /// The side that reported it.
    pub class: ErrorSide,
    /// The scrubbed message, at most 500 characters.
    pub message: String,
    /// Where a fuller diagnostic is kept.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub diagnostic_ref: Option<String>,
}

/// `commit.intent`: the hub is about to commit a worker Run's work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommitIntent {
    /// The Task whose work is committed.
    pub task: TaskKey,
    /// The Task's worktree.
    #[schemars(with = "eawf_model::rows::RepoPath")]
    pub worktree: RelPath,
    /// The worktree's HEAD before the commit.
    pub base_head: ObjectId,
    /// The tree written for the commit.
    pub tree: ObjectId,
    /// The digest of the commit message.
    pub message_sha256: Digest,
}

/// `commit.done`: the commit a `commit.intent` announced was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommitDone {
    /// The Task.
    pub task: TaskKey,
    /// The commit.
    pub oid: ObjectId,
}

/// The jail tier that decided a boundary event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u8", into = "u8")]
pub enum DecisionTier {
    /// Tier 1: the rule table.
    Rule,
    /// Tier 2: the reviewer.
    Reviewer,
    /// Tier 3: the operator.
    Operator,
}

impl TryFrom<u8> for DecisionTier {
    type Error = FormError;

    /// Accepts 1, 2 or 3.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] for any other number.
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Rule),
            2 => Ok(Self::Reviewer),
            3 => Ok(Self::Operator),
            _ => Err(FormError {
                what: "a decision tier of 1, 2 or 3",
                value: value.to_string(),
            }),
        }
    }
}

impl From<DecisionTier> for u8 {
    fn from(tier: DecisionTier) -> Self {
        match tier {
            DecisionTier::Rule => 1,
            DecisionTier::Reviewer => 2,
            DecisionTier::Operator => 3,
        }
    }
}

/// What a boundary decision did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxVerdict {
    /// The call went ahead.
    Allow,
    /// The call was refused.
    Deny,
}

/// Who decided a boundary event: `rule`, `reviewer:<RUN>` or `operator`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub enum DecidedBy {
    /// The rule table.
    Rule,
    /// The reviewer Run.
    Reviewer(RunKey),
    /// The operator.
    Operator,
}

impl TryFrom<String> for DecidedBy {
    type Error = FormError;

    /// Accepts `rule`, `operator` or `reviewer:` and a Run key.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] naming the three forms otherwise.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let run = value
            .strip_prefix("reviewer:")
            .and_then(|key| key.parse::<RunKey>().ok());
        match (value.as_str(), run) {
            ("rule", _) => Ok(Self::Rule),
            ("operator", _) => Ok(Self::Operator),
            (_, Some(run)) => Ok(Self::Reviewer(run)),
            _ => Err(FormError {
                what: "rule, operator or reviewer:<RUN>",
                value,
            }),
        }
    }
}

impl From<DecidedBy> for String {
    fn from(by: DecidedBy) -> Self {
        match by {
            DecidedBy::Rule => "rule".to_owned(),
            DecidedBy::Reviewer(run) => format!("reviewer:{run}"),
            DecidedBy::Operator => "operator".to_owned(),
        }
    }
}

/// How long a grant holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    /// This call only.
    Once,
    /// Until the Run ends.
    Run,
    /// Until the skill job ends.
    Job,
    /// In the repository's settings.
    Repository,
}

/// `sandbox_decision`: one tier 1, 2 or 3 boundary event of a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SandboxDecision {
    /// The Run.
    pub run: RunKey,
    /// The Run's activity, which opened its classes.
    pub activity: Activity,
    /// The skill job; absent for a Run bound to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobKey>,
    /// The tier that decided.
    pub tier: DecisionTier,
    /// What it decided.
    pub decision: SandboxVerdict,
    /// The id of the rule applied.
    pub rule_id: String,
    /// The class of the call.
    pub class: String,
    /// The host class or path class of the target, never a URL or an
    /// absolute path.
    pub target_class: String,
    /// Who decided.
    pub decided_by: DecidedBy,
    /// How long a grant holds; null for a refusal.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub scope: Option<GrantScope>,
    /// The digest of the Run's jail policy.
    pub policy_digest: Digest,
}

/// `notice`: an inbox item the hub filed, updated or cleared. A later
/// notice with the same key takes the place of the earlier one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    /// The item's key, the same on each update.
    pub key: String,
    /// What kind of item it is, such as `admission_waiting`.
    pub code: String,
    /// The text shown.
    pub text: String,
    /// The entity it is about.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schemars(required)]
    pub subject: Option<Urn>,
    /// Whether the item cleared.
    pub cleared: bool,
}

/// `question.set`: a question set the hub opened, with its questions in
/// the set's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionSetOpened {
    /// The `question.open` request the record answers.
    pub request: RequestStamp,
    /// The set.
    pub set: QuestionSet,
    /// Its questions.
    pub questions: Vec<Question>,
}

/// `jail.pc_check`: the Windows jail check on the operator's PC before a
/// stable release; a `state` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JailPcCheck {
    /// The commit checked.
    pub sha: ObjectId,
    /// The check's exit status; 0 only when every step passed.
    pub exit: i32,
    /// The PC's Windows build.
    pub windows_build: String,
    /// The digest of the binary checked.
    pub binary_sha256: Digest,
    /// The digest of the release archive checked.
    pub archive_sha256: Digest,
    /// When the check ran.
    pub at: UtcMillis,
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
    Task(Box<TaskRow>),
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

/// `plan.applied`: an approved PlanRevision took effect. The one record is
/// the whole change, so no log holds a plan applied in part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanApplied {
    /// The applied revision.
    pub plan: PlanRevisionKey,
    /// The applied parent it takes the place of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<PlanRevisionKey>,
    /// The Milestone's whole row, with its new status.
    pub milestone: MilestoneRow,
    /// The Batches the plan adds, in plan order.
    pub batches: Vec<BatchRow>,
    /// The Tasks the plan adds and the DRAFT Tasks it promotes, by
    /// priority, then by plan position.
    pub tasks: Vec<TaskRow>,
    /// The Tasks of the parent the plan drops.
    pub cancelled: Vec<TaskKey>,
    /// The request that applied the plan. The hub stamps every record it
    /// writes, so a repeated apply finds its receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestStamp>,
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

/// `finding.recorded`: a finding of an audit or a review as it stands now. A
/// later record of the same scope, lens and finding id replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindingRecorded {
    /// What was audited or reviewed, such as a Batch.
    pub scope_ref: Urn,
    /// The Task the finding is about; absent for one about the whole scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskKey>,
    /// The finding.
    pub finding: Finding,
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
    /// `plan.applied`.
    PlanApplied(Box<PlanApplied>) = "plan.applied", Some(StreamName::State);
    /// `record.appended`.
    RecordAppended(RecordAppended) = "record.appended", Some(StreamName::State);
    /// `evidence.recorded`.
    EvidenceRecorded(EvidenceRecorded) = "evidence.recorded", Some(StreamName::State);
    /// `finding.recorded`.
    FindingRecorded(Box<FindingRecorded>) = "finding.recorded", Some(StreamName::State);
    // The two largest payloads are boxed so every other record stays small.
    /// `run.open`.
    RunOpen(Box<RunOpen>) = "run.open", Some(StreamName::Run);
    /// `run.launch`.
    RunLaunch(RunLaunch) = "run.launch", Some(StreamName::Run);
    /// `run.phase`.
    RunPhase(RunPhase) = "run.phase", Some(StreamName::Run);
    /// `run.session`.
    RunSession(RunSession) = "run.session", Some(StreamName::Run);
    /// `run.checkpoint`.
    RunCheckpoint(RunCheckpoint) = "run.checkpoint", Some(StreamName::Run);
    /// `run.report`.
    RunReport(Box<RunReport>) = "run.report", Some(StreamName::State);
    /// `batch.step`.
    BatchStep(BatchStep) = "batch.step", Some(StreamName::Run);
    /// `login.paused`.
    LoginPaused(LoginPaused) = "login.paused", Some(StreamName::Run);
    /// `usage`.
    Usage(Usage) = "usage", Some(StreamName::Run);
    /// `rate_limit`.
    RateLimit(RateLimit) = "rate_limit", Some(StreamName::Run);
    /// `run.stall`.
    RunStall(RunStall) = "run.stall", Some(StreamName::Run);
    /// `budget.crossing`.
    BudgetCrossing(BudgetCrossing) = "budget.crossing", Some(StreamName::Run);
    /// `run.error`.
    RunError(RunError) = "run.error", Some(StreamName::Run);
    /// `commit.intent`.
    CommitIntent(CommitIntent) = "commit.intent", Some(StreamName::Run);
    /// `commit.done`.
    CommitDone(CommitDone) = "commit.done", Some(StreamName::Run);
    /// `sandbox_decision`.
    SandboxDecision(SandboxDecision) = "sandbox_decision", Some(StreamName::Run);
    /// `notice`.
    Notice(Notice) = "notice", Some(StreamName::Run);
    /// `question.set`.
    QuestionSet(Box<QuestionSetOpened>) = "question.set", Some(StreamName::State);
    /// `jail.pc_check`.
    JailPcCheck(JailPcCheck) = "jail.pc_check", Some(StreamName::State);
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
            ("BatchStep", root::<BatchStep>()),
            ("BlobRef", root::<BlobRef>()),
            ("BudgetCrossing", root::<BudgetCrossing>()),
            ("CommitDone", root::<CommitDone>()),
            ("CommitIntent", root::<CommitIntent>()),
            ("CriterionEvidence", root::<CriterionEvidence>()),
            ("EntityCreated", root::<EntityCreated>()),
            ("EntityEdited", root::<EntityEdited>()),
            ("EntityStatusSet", root::<EntityStatusSet>()),
            ("Envelope", root::<Envelope<Value>>()),
            ("EvidenceRecorded", root::<EvidenceRecorded>()),
            ("FindingRecorded", root::<FindingRecorded>()),
            ("ImportAlias", root::<ImportAlias>()),
            ("JailPcCheck", root::<JailPcCheck>()),
            ("LegacyDecisionRecord", root::<LegacyDecisionRecord>()),
            ("LegacyEntity", root::<LegacyEntity>()),
            ("LegacyRef", root::<LegacyRef>()),
            ("LoginPaused", root::<LoginPaused>()),
            ("MemoryNoteRecord", root::<MemoryNoteRecord>()),
            ("MilestoneSealed", root::<MilestoneSealed>()),
            ("Notice", root::<Notice>()),
            ("PlanApplied", root::<PlanApplied>()),
            ("PlanSubmitted", root::<PlanSubmitted>()),
            ("QuestionSetOpened", root::<QuestionSetOpened>()),
            ("RateLimit", root::<RateLimit>()),
            ("RecordAppended", root::<RecordAppended>()),
            ("RunCheckpoint", root::<RunCheckpoint>()),
            ("RunError", root::<RunError>()),
            ("RunLaunch", root::<RunLaunch>()),
            ("RunOpen", root::<RunOpen>()),
            ("RunPhase", root::<RunPhase>()),
            ("RunReport", root::<RunReport>()),
            ("RunSession", root::<RunSession>()),
            ("RunStall", root::<RunStall>()),
            ("RunStatusSet", root::<RunStatusSet>()),
            ("SandboxDecision", root::<SandboxDecision>()),
            ("SegmentOpen", root::<SegmentOpen>()),
            ("TaskStatusSet", root::<TaskStatusSet>()),
            ("Usage", root::<Usage>()),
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
    fn dispatched_step_reads_with_and_without_its_head() {
        let old = json!({"provider_session": "session"});
        let read: DispatchedRef = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(read.head, None);
        assert_eq!(serde_json::to_value(&read).unwrap(), old);

        let head = "0123456789abcdef0123456789abcdef01234567";
        let new = json!({"provider_session": "session", "head": head});
        let read: DispatchedRef = serde_json::from_value(new.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), new);
    }

    #[test]
    fn gated_step_reads_with_and_without_its_commit_and_failed_gates() {
        let old = json!({"passed": true});
        let read: GatedRef = serde_json::from_value(old.clone()).unwrap();
        assert_eq!((read.commit.as_ref(), read.failed.len()), (None, 0));
        assert_eq!(serde_json::to_value(&read).unwrap(), old);

        let mut line = json!({
            "batch": "BAT-0001", "task": "ABC-0001", "run": "RUN-00000001", "step": "gated",
            "ref": {
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "passed": false,
                "failed": ["lint"],
            },
            "at": "2027-01-14T09:12:40.118Z",
        });
        let read: BatchStep = serde_json::from_value(line.clone()).unwrap();
        assert!(matches!(&read.step, BatchStepDone::Gated(gated) if gated.failed == ["lint"]));
        assert_eq!(serde_json::to_value(&read).unwrap(), line);
        line["step"] = json!("landed");
        assert!(serde_json::from_value::<BatchStep>(line).is_err());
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
        let record = line(Body::RunStatus(RunStatusSet::moved(
            "RUN-00000001".parse().unwrap(),
            RunStatus::Running,
            None,
        )));
        let text = record.to_line().unwrap();
        assert!(!text.contains("request"), "{text}");
        assert_eq!(Record::parse_line(&text).unwrap(), record);

        let stamped = line(Body::RunStatus(RunStatusSet::moved(
            "RUN-00000001".parse().unwrap(),
            RunStatus::Running,
            Some(stamp("k")),
        )));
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
