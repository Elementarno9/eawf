//! The skill job record and the `job.start` request: the closed kinds,
//! statuses and journal steps of a job, its `job.json` record and
//! `job.step` journal entry, and the request and answer types of
//! `job.start` and `job.control` with the refusal rules they carry.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{DomainError, ErrorCode};
use crate::keys::{JobKey, ProjectCode, QuestionKey, QuestionSetKey, RunKey};
use crate::urn::Urn;

/// The closed set of job kinds; a kind is also the id of the skill the job
/// runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// A study in rounds with peer review.
    Research,
    /// A proof of concept built in a scratch worktree.
    Spike,
    /// Design options the operator chooses between.
    Mockup,
}

impl JobKind {
    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Spike => "spike",
            Self::Mockup => "mockup",
        }
    }

    /// Returns the root this kind's job folders lie under, picked from the
    /// two roots the caller supplies: a mockup shares the research root.
    ///
    /// The roots are repository paths, which this leaf crate does not
    /// spell, so the code that decodes a [`JobStartAnswer`] passes them in
    /// and checks the folder with [`JobStartAnswer::check_folder`].
    #[must_use]
    pub const fn root<'a>(self, research: &'a str, spikes: &'a str) -> &'a str {
        match self {
            Self::Research | Self::Mockup => research,
            Self::Spike => spikes,
        }
    }
}

/// The closed set of job statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Started, with no Run launched yet.
    Queued,
    /// A round Run is live.
    Running,
    /// A question of the job is open.
    Waiting,
    /// The job finished with a brief.
    Done,
    /// A step failed; `retry` re-runs it.
    Failed,
    /// The operator cancelled the job.
    Cancelled,
}

impl JobStatus {
    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The egress class of a job, the top-level `web` field of `job.start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebAccess {
    /// The documentation domains only; the value of an absent `web`.
    #[default]
    Docs,
    /// Up to 20 new public domains admitted by rule before a reviewer
    /// decides.
    Ask,
    /// Any public domain, after the operator seals an open-web question.
    Open,
}

impl WebAccess {
    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Docs => "docs",
            Self::Ask => "ask",
            Self::Open => "open",
        }
    }
}

/// The closed set of steps a `job.step` journal entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStepKind {
    /// A round began.
    RoundStarted,
    /// The round's lead Run reported its draft.
    Drafted,
    /// Every reviewer Run of the round reported.
    Reviewed,
    /// A round Run ended blocked on a question.
    Asked,
    /// A Run reconciled the review findings.
    Reconciled,
    /// The brief is written and the job has its verdict.
    Finished,
}

/// The run limits of a job, derived from the skill argument `budget_eu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobBudget {
    /// The cap on summed agent turns.
    pub turns: u32,
    /// The cap on summed tokens.
    pub tokens: u64,
}

/// One round of a job in `job.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobRound {
    /// The round number, from 1.
    pub n: u32,
    /// The round's lead Run.
    pub run: RunKey,
    /// The reviewer Runs of the round.
    pub reviewers: Vec<RunKey>,
    /// The question set the round opened, if it asked.
    pub qset: Option<QuestionSetKey>,
    /// Whether the reviewers left no finding open.
    pub converged: bool,
}

/// The `job.json` record of one job, written by the hub into the job
/// folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    /// The job's key.
    pub job: JobKey,
    /// The job's kind.
    pub kind: JobKind,
    /// The skill the job runs.
    pub skill: JobKind,
    /// The skill arguments as `job.start` received them.
    pub args: Map<String, Value>,
    /// The Milestone or Task the job informs, if any.
    pub scope_ref: Option<Urn>,
    /// The resolved egress class.
    pub web: WebAccess,
    /// The job's status.
    pub status: JobStatus,
    /// The job's run limits.
    pub budget: JobBudget,
    /// The rounds so far, oldest first.
    pub rounds: Vec<JobRound>,
    /// The verdict, set when the job finishes.
    pub verdict: Option<String>,
    /// Why the job stopped, such as `budget`, set when it stops.
    pub stop_reason: Option<String>,
}

/// One `job.step` journal entry: a step of a job that completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStep {
    /// The job's key.
    pub job: JobKey,
    /// The round the step belongs to, from 1.
    pub round: u32,
    /// The step that completed.
    pub step: JobStepKind,
    /// The Run the step belongs to; null before the round's Run starts.
    pub run: Option<RunKey>,
    /// When the step completed, RFC 3339.
    pub at: String,
}

/// The request of `job.start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStartParams {
    /// The repository the job runs in.
    pub repo: ProjectCode,
    /// The skill to run as a job.
    pub skill: JobKind,
    /// The skill arguments, checked against the skill's closed schema.
    pub args: Map<String, Value>,
    /// The Milestone or Task the job informs; it adds no Task.
    pub scope_ref: Option<Urn>,
    /// The egress class; absent means [`WebAccess::Docs`].
    pub web: Option<WebAccess>,
    /// The key that makes a repeated request a replay.
    pub idempotency_key: String,
}

impl JobStartParams {
    /// Applies the two `web` rules of `job.start` and returns the egress
    /// class the job runs with.
    ///
    /// # Errors
    ///
    /// Returns a `job_args_invalid` refusal when `args` holds a `web` key,
    /// which belongs only at the top level, or when `web` is sent for a
    /// skill other than research, the only kind with an open-web question
    /// and a domain quota.
    pub fn resolve_web(&self) -> Result<WebAccess, DomainError> {
        if self.args.contains_key("web") {
            return Err(self.args_invalid(
                "args.web",
                "web is a top-level field of job.start, never a skill argument",
                "move web out of args to the top level of the request",
            ));
        }
        match self.web {
            Some(web) if self.skill != JobKind::Research => Err(self.args_invalid(
                "web",
                &format!("web {} is accepted only for research", web.as_str()),
                "remove web from the request",
            )),
            web => Ok(web.unwrap_or_default()),
        }
    }

    fn args_invalid(&self, field: &str, reason: &str, remediation: &str) -> DomainError {
        DomainError {
            code: ErrorCode::JobArgsInvalid,
            message: format!(
                "job.start: {} refused its arguments: {field}: {reason}",
                self.skill.as_str()
            ),
            entity_ref: Some(field.to_owned()),
            guard: None,
            remediation: remediation.to_owned(),
        }
    }
}

/// The answer of `job.start`. Its folder lies under the root of its kind,
/// so a parsed answer whose folder is elsewhere is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "JobStartAnswerWire", into = "JobStartAnswerWire")]
pub struct JobStartAnswer {
    /// The job's key.
    pub job: JobKey,
    /// The job's kind.
    pub kind: JobKind,
    /// The job's status.
    pub status: JobStatus,
    /// The job folder, `<root><DATE>-<SLUG>/` under the root of its kind;
    /// [`JobStartAnswer::check_folder`] checks it.
    pub folder: String,
    /// The open-web question when `web` is `open`; the job stays queued
    /// until it seals.
    pub question: Option<QuestionKey>,
    /// Whether this answer replays an earlier request with the same key.
    pub replayed: bool,
}

/// The wire form of [`JobStartAnswer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JobStartAnswerWire {
    job: JobKey,
    kind: JobKind,
    status: JobStatus,
    folder: String,
    question: Option<QuestionKey>,
    replayed: bool,
}

/// A job folder that is not `<DATE>-<SLUG>/` under the root of its kind.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{folder:?} is not a {} job folder: expected {root}<DATE>-<SLUG>/", kind.as_str())]
pub struct JobFolderError {
    /// The job's kind.
    pub kind: JobKind,
    /// The root the folder was checked against.
    pub root: String,
    /// The refused folder.
    pub folder: String,
}

impl JobStartAnswer {
    /// Checks that the folder is `<root><DATE>-<SLUG>/`.
    ///
    /// The root is a repository path, which this leaf crate does not spell,
    /// so the code that parses an answer supplies it and calls this check.
    /// `root` is the repository-relative root of the answer's kind, ending
    /// in `/`, as [`JobKind::root`] picks it; a mockup shares the research
    /// root, so the library lists both from one folder scan.
    ///
    /// # Errors
    ///
    /// Returns [`JobFolderError`] when the folder is not under `root` or its
    /// name is not `YYYY-MM-DD-<slug>` followed by `/`.
    pub fn check_folder(&self, root: &str) -> Result<(), JobFolderError> {
        let valid = self
            .folder
            .strip_prefix(root)
            .and_then(|name| name.strip_suffix('/'))
            .is_some_and(is_date_slug);
        if valid {
            return Ok(());
        }
        Err(JobFolderError {
            kind: self.kind,
            root: root.to_owned(),
            folder: self.folder.clone(),
        })
    }
}

impl From<JobStartAnswerWire> for JobStartAnswer {
    fn from(wire: JobStartAnswerWire) -> Self {
        Self {
            job: wire.job,
            kind: wire.kind,
            status: wire.status,
            folder: wire.folder,
            question: wire.question,
            replayed: wire.replayed,
        }
    }
}

impl From<JobStartAnswer> for JobStartAnswerWire {
    fn from(answer: JobStartAnswer) -> Self {
        Self {
            job: answer.job,
            kind: answer.kind,
            status: answer.status,
            folder: answer.folder,
            question: answer.question,
            replayed: answer.replayed,
        }
    }
}

/// Returns whether `name` is `YYYY-MM-DD-<slug>` with a non-empty slug
/// that holds no path separator of either platform.
fn is_date_slug(name: &str) -> bool {
    let Some((date, slug)) = name.split_at_checked(10) else {
        return false;
    };
    let date_shape = date.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        _ => b.is_ascii_digit(),
    });
    date_shape
        && slug
            .strip_prefix('-')
            .is_some_and(|slug| !slug.is_empty() && !slug.contains(['/', '\\']))
}

/// The closed set of `job.control` actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobAction {
    /// Add one round to a research job.
    Deepen,
    /// Cancel the job's live Runs and the job.
    Cancel,
    /// Re-run the last failed step.
    Retry,
}

impl JobAction {
    /// Returns the name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deepen => "deepen",
            Self::Cancel => "cancel",
            Self::Retry => "retry",
        }
    }
}

/// The request of `job.control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobControlParams {
    /// The job to act on.
    pub job: JobKey,
    /// The action.
    pub action: JobAction,
    /// The key that makes a repeated request a replay.
    pub idempotency_key: String,
}

impl JobControlParams {
    /// Checks the action against the job's kind and status: `deepen` needs
    /// a research job that is neither cancelled nor failed, `cancel` a job
    /// that has not finished, and `retry` a failed job.
    ///
    /// # Errors
    ///
    /// Returns a `job_action_refused` refusal naming the job when the
    /// action does not apply.
    pub fn admit(&self, kind: JobKind, status: JobStatus) -> Result<(), DomainError> {
        use JobStatus::{Cancelled, Done, Failed};
        let refusal = match self.action {
            JobAction::Deepen if kind != JobKind::Research => Some(format!(
                "deepen applies only to research, not {}",
                kind.as_str()
            )),
            JobAction::Deepen if matches!(status, Cancelled | Failed) => Some(format!(
                "deepen does not apply to a {} job",
                status.as_str()
            )),
            JobAction::Cancel if matches!(status, Done | Failed | Cancelled) => Some(format!(
                "cancel does not apply to a finished job, which is {}",
                status.as_str()
            )),
            JobAction::Retry if status != Failed => Some(format!(
                "retry applies only to a failed job, not a {} one",
                status.as_str()
            )),
            JobAction::Deepen | JobAction::Cancel | JobAction::Retry => None,
        };
        match refusal {
            None => Ok(()),
            Some(reason) => Err(DomainError {
                code: ErrorCode::JobActionRefused,
                message: format!(
                    "job.control {} on {}: {reason}",
                    self.action.as_str(),
                    self.job
                ),
                entity_ref: Some(self.job.to_string()),
                guard: None,
                remediation: String::new(),
            }),
        }
    }
}

/// The answer of `job.control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobControlAnswer {
    /// The job acted on.
    pub job: JobKey,
    /// The job's status after the action.
    pub status: JobStatus,
    /// The round now running or next.
    pub round: u32,
    /// Whether this answer replays an earlier request with the same key.
    pub replayed: bool,
}

/// A reference to a job some operation started: a skill job, or the job an
/// `on_seal` effect or `memory.review` starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum JobRef {
    /// A skill job.
    Skill(SkillJobRef),
    /// An effect job.
    Effect(EffectJobRef),
}

/// The [`JobRef`] of a skill job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillJobRef {
    /// The job's key.
    pub job: JobKey,
    /// The job's kind.
    pub kind: JobKind,
}

/// The [`JobRef`] of an effect job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectJobRef {
    /// The effect job's id.
    pub effect_job: String,
}
