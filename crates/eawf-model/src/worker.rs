//! The JSON-lines protocol between the hub and a worker, and the
//! `AgentReport` every worker ends with. The worker's output is untrusted
//! input to the hub, so each line is read by a closed model: an unknown
//! kind or field is a [`ProtocolViolation`], which ends the Run with exit
//! class `protocol_violation`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::keys::{CriterionKey, Digest, RunKey};
use crate::question::QuestionSet;
use crate::rows::RepoPath;
use crate::run::RunExitClass;
use crate::seal::Outcome;

/// One line a worker writes to the hub; `kind` names the message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind")]
pub enum WorkerToHub {
    /// The first line of a Run: what the worker applied.
    #[serde(rename = "hello")]
    Hello(Hello),
    /// One provider message, forwarded whole.
    #[serde(rename = "event")]
    Event(WorkerEvent),
    /// A tool call outside tier 0, for the hub's rule table to decide.
    #[serde(rename = "guard.judge")]
    GuardJudge(GuardJudge),
    /// A call of an eawf tool.
    #[serde(rename = "tool.call")]
    ToolCall(ToolCall),
    /// The worker's final report, boxed because a report with a question
    /// set is several times the size of any other message.
    #[serde(rename = "report")]
    Report(Box<ReportMessage>),
}

impl WorkerToHub {
    /// Parses one line a worker wrote.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolViolation`] when `line` is not one message of
    /// the closed protocol: not JSON, an unknown `kind`, a missing or
    /// unknown field, or a field of the wrong type.
    pub fn parse(line: &str) -> Result<Self, ProtocolViolation> {
        serde_json::from_str(line).map_err(|error| ProtocolViolation {
            detail: error.to_string(),
        })
    }
}

/// A worker line the closed protocol does not admit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("protocol_violation: {detail}")]
pub struct ProtocolViolation {
    /// What the parser refused, as it names it.
    pub detail: String,
}

impl ProtocolViolation {
    /// Returns the exit class the Run ends with.
    #[must_use]
    pub const fn exit_class(&self) -> RunExitClass {
        RunExitClass::ProtocolViolation
    }
}

/// The `hello` message: the values the worker applied, which the hub
/// records on the Run and checks against the configured login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    /// The worker protocol version, `<major>.<minor>`.
    pub protocol: String,
    /// The effort the provider applied, as it names it; `unsupported`
    /// when the provider takes no effort option.
    pub effort_applied: String,
    /// The model the provider applied.
    pub model_applied: String,
    /// The Agent SDK version; `None` for a worker without the SDK.
    pub sdk_version: Option<String>,
    /// The version of the provider's program.
    pub cli_version: String,
    /// The login the provider used.
    pub auth_source: AuthSource,
    /// The prompt cache lifetime the provider applied.
    pub cache_ttl: CacheTtl,
}

/// The login a provider used, as the worker maps the provider's own name
/// for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthSource {
    /// A plan login.
    Subscription,
    /// An API key, also one an API key helper supplies.
    ApiKey,
    /// Any other credential, such as a cloud provider's; it never equals a
    /// configured login, so the hub ends the Run `auth_mismatch`.
    ThirdParty,
    /// No login: the program found no sign-in it can use, so its provider
    /// refuses the first turn.
    None,
}

/// The prompt cache lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum CacheTtl {
    /// Five minutes, the API default.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// One hour.
    #[serde(rename = "1h")]
    OneHour,
}

/// The `event` message: one SDK message or app-server notification. The
/// hub converts it to transcript events and facts, so its content is not
/// part of this protocol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerEvent {
    /// The provider message as the provider wrote it.
    pub payload: Value,
}

/// The `guard.judge` message: one tool call outside tier 0. The hub
/// answers it with a [`Judgement`] carrying the same `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardJudge {
    /// The worker's id for the request, unique within the Run, which the
    /// answer repeats.
    pub id: u64,
    /// The Run the call belongs to.
    pub run: RunKey,
    /// The tool's name.
    pub tool: String,
    /// The action class the worker's compiled table gave the call.
    pub class: String,
    /// The host class or path class the call targets; never a full URL
    /// or an absolute path.
    pub target_class: String,
    /// The digest of the call's input.
    pub input_digest: Digest,
}

/// The `tool.call` message: one call of an eawf tool. The hub answers
/// with the operation's result or a typed refusal, carrying the same `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The worker's id for the request, unique within the Run, which the
    /// answer repeats.
    pub id: u64,
    /// The hub operation the tool calls, such as `question.read`.
    pub operation: String,
    /// The operation's request.
    pub params: Map<String, Value>,
}

/// The `report` message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportMessage {
    /// The worker's report.
    pub report: AgentReport,
}

/// One line the hub writes to a worker: a control message, whose `kind`
/// names it, or the answer to a worker request, which carries the
/// request's id instead of a kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum HubToWorker {
    /// A control message.
    Control(HubControl),
    /// The answer to a `guard.judge` or `tool.call` request.
    Answer(HubAnswer),
}

/// A control message from the hub; `kind` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubControl {
    /// Adds a user message to the Run.
    Steer {
        /// When the message reaches the agent.
        priority: SteerPriority,
        /// The message.
        text: String,
    },
    /// Stops the current turn; the Run stays live.
    Interrupt {},
    /// Stops the Run.
    Cancel {},
}

/// When a steer message reaches the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SteerPriority {
    /// After the current turn: a nudge.
    Next,
    /// At once: an operator answer.
    Now,
}

/// The hub's answer to one worker request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HubAnswer {
    /// The `id` of the request answered.
    pub answer: u64,
    /// The answer.
    pub reply: Reply,
}

/// The body of a [`HubAnswer`]; its one key names the kind of answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The decision on a `guard.judge` request.
    Judgement(Judgement),
    /// The result of a `tool.call` request: the operation's typed result.
    Result(Value),
    /// A `tool.call` request the hub refused.
    Refusal(Refusal),
}

/// The hub's decision on a `guard.judge` request; `decision` names it, and
/// every decision names the rule that made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub enum Judgement {
    /// The call may run.
    Allow {
        /// The rule that allowed it.
        rule_id: String,
    },
    /// The call is refused.
    Deny {
        /// The refusal, which names the rule.
        refusal: Refusal,
    },
    /// A reviewer Run decides; the call waits for it.
    Review {
        /// The rule that sent the call to review.
        rule_id: String,
    },
}

/// A typed refusal of a worker request: what the agent reads and acts on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    /// Always `true`; marks the object as a refusal where the worker
    /// appends it to a tool result.
    pub denied: Denied,
    /// The rule that refused, such as `egress.default_deny`.
    pub rule_id: String,
    /// The tier of the decision ladder that decided.
    pub tier: RefusalTier,
    /// One sentence naming the class and why it is closed.
    pub reason: String,
    /// One sentence naming the tool to call or the fact to act on.
    pub remedy: String,
}

/// The `denied` marker of a [`Refusal`], which is `true` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "bool", into = "bool")]
pub struct Denied;

/// A `denied` value of `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("denied must be true")]
pub struct DeniedFalse;

impl TryFrom<bool> for Denied {
    type Error = DeniedFalse;

    /// Accepts `true`.
    ///
    /// # Errors
    ///
    /// Returns [`DeniedFalse`] for `false`.
    fn try_from(value: bool) -> Result<Self, Self::Error> {
        if value { Ok(Self) } else { Err(DeniedFalse) }
    }
}

impl From<Denied> for bool {
    fn from(_: Denied) -> Self {
        true
    }
}

/// The tier of the decision ladder that refused a request, `1` to `3` on
/// the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u8", into = "u8")]
pub enum RefusalTier {
    /// A deterministic rule.
    Rule = 1,
    /// A reviewer Run.
    Reviewer = 2,
    /// The operator.
    Operator = 3,
}

/// A tier number outside 1 to 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not a refusal tier: expected 1, 2 or 3")]
pub struct UnknownTier(pub u8);

impl TryFrom<u8> for RefusalTier {
    type Error = UnknownTier;

    /// Maps a tier number to its tier.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownTier`] for a number outside 1 to 3.
    fn try_from(tier: u8) -> Result<Self, Self::Error> {
        match tier {
            1 => Ok(Self::Rule),
            2 => Ok(Self::Reviewer),
            3 => Ok(Self::Operator),
            other => Err(UnknownTier(other)),
        }
    }
}

impl From<RefusalTier> for u8 {
    fn from(tier: RefusalTier) -> Self {
        tier as Self
    }
}

/// The report a worker of either provider ends its Run with. A question
/// set comes only with a `blocked` verdict, so a parsed report holding one
/// with another verdict is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AgentReportWire", into = "AgentReportWire")]
pub struct AgentReport {
    /// The Run's verdict.
    pub verdict: Verdict,
    /// One outcome per declared criterion.
    pub criteria: Vec<CriterionReport>,
    /// The repository paths the Run changed, which the hub stages; empty
    /// for a Run with no worktree.
    pub changed_paths: Vec<RepoPath>,
    /// The files of the Run's `out/` folder to keep.
    pub artifacts: Vec<Artifact>,
    /// Work left for later.
    pub followups: Vec<String>,
    /// What the Run did.
    pub summary: String,
    /// The questions the operator must answer; set only with
    /// [`Verdict::Blocked`].
    pub question_set: Option<QuestionSet>,
}

/// The wire form of [`AgentReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AgentReportWire {
    verdict: Verdict,
    criteria: Vec<CriterionReport>,
    changed_paths: Vec<RepoPath>,
    artifacts: Vec<Artifact>,
    followups: Vec<String>,
    summary: String,
    question_set: Option<QuestionSet>,
}

/// A report holding a question set with a verdict other than `blocked`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a question_set comes only with verdict blocked, not {verdict:?}")]
pub struct QuestionSetNotBlocked {
    /// The report's verdict.
    pub verdict: Verdict,
}

impl TryFrom<AgentReportWire> for AgentReport {
    type Error = QuestionSetNotBlocked;

    fn try_from(wire: AgentReportWire) -> Result<Self, Self::Error> {
        if wire.question_set.is_some() && wire.verdict != Verdict::Blocked {
            return Err(QuestionSetNotBlocked {
                verdict: wire.verdict,
            });
        }
        Ok(Self {
            verdict: wire.verdict,
            criteria: wire.criteria,
            changed_paths: wire.changed_paths,
            artifacts: wire.artifacts,
            followups: wire.followups,
            summary: wire.summary,
            question_set: wire.question_set,
        })
    }
}

impl From<AgentReport> for AgentReportWire {
    fn from(report: AgentReport) -> Self {
        Self {
            verdict: report.verdict,
            criteria: report.criteria,
            changed_paths: report.changed_paths,
            artifacts: report.artifacts,
            followups: report.followups,
            summary: report.summary,
            question_set: report.question_set,
        }
    }
}

/// The verdict of a Run's report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Every criterion is met and evidenced.
    Pass,
    /// Done, with work left for later.
    PassWithFollowups,
    /// The work does not meet its criteria.
    Fail,
    /// The Run cannot go on without an answer.
    Blocked,
}

/// The outcome of one declared criterion in a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriterionReport {
    /// The criterion's id in its Task.
    pub id: CriterionKey,
    /// Whether it is met.
    pub outcome: Outcome,
    /// The evidence: gate commands with their exit status, source
    /// citations or URNs.
    pub evidence_refs: Vec<String>,
}

/// One file of the Run's `out/` folder the worker asks the hub to keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// The file's path relative to `out/`.
    pub path: RepoPath,
    /// What the file is.
    pub kind: ArtifactKind,
    /// The lowercase hex SHA-256 of the file, which the hub checks.
    pub sha256: String,
}

/// What a kept artifact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// A job's brief.
    Brief,
    /// One research round's draft.
    Round,
    /// A review of a round or a change.
    Review,
    /// The sources a study read.
    Sources,
    /// A spike's result.
    Spike,
    /// A mockup's options.
    Mockup,
    /// Any other report.
    Report,
}
