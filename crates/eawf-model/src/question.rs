//! The question set record: the set, its questions, their options and
//! display blocks, and the sealed answer. Every model is closed, and the
//! `gate` and `on_seal` sets admit no further value, so a question of a
//! later build cannot slip past an older reader. The records live in the
//! local log; only the forms [`Resolution::approval_by`],
//! [`Resolution::decision_by`] and [`Gate::committed_form`] name ever reach
//! committed state.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::decision::DecisionBy;
use crate::error::{DomainError, ErrorCode};
use crate::keys::{
    BatchKey, DecisionKey, Digest, JobKey, MilestoneKey, OperatorKey, PlanRevisionKey, QuestionKey,
    QuestionSetKey, RunKey, SettingLeaf, TaskKey,
};
use crate::plan::{EffortBucket, PlanRevisionProposal};
use crate::rows::{BatchRow, MilestoneRow, RepoPath, TaskRow};
use crate::seal::{ApprovalBy, ApprovalKind, SettingAnswer, UtcTimestamp, Version, schema_refusal};
use crate::urn::Urn;

const SET_TITLE_MAX: usize = 72;
const SET_INTRO_MAX: usize = 2_000;
/// A validation bound, not a host limit: paging splits a set across
/// dialogs.
const SET_QUESTIONS_MAX: usize = 64;
const HEADER_MAX: usize = 12;
const QUESTION_MAX: usize = 300;
const SUMMARY_MAX: usize = 240;
const BODY_MAX: usize = 4_000;
const AUTHORED_OPTIONS: std::ops::RangeInclusive<usize> = 2..=4;
const OPTION_ID_MAX: usize = 32;
/// Claude Code joins multi-select labels with ", ", so a label holds no
/// comma and stays short enough for a dialog row.
const LABEL_MAX: usize = 60;
const NOTE_MAX: usize = 2_000;
const ASCII_MAX: usize = 2_000;
const ASCII_LINES_MAX: usize = 24;
const SVG_MAX: usize = 131_072;
const WIREFRAME_WIDTH_MAX: u32 = 100;
/// The ids an operator-added option takes, one per added option.
const ADDED_OPTION_IDS: [&str; 4] = ["own_1", "own_2", "own_3", "own_4"];

/// What a question asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// Permission for an act; never defaulted and bound to a digest.
    Approval,
    /// A choice between paths.
    Fork,
    /// A choice recorded as a Decision.
    Decision,
}

/// The gate a question passes, which selects the setting that may answer
/// it in advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Approval of a PlanRevision.
    Plan,
    /// Opening the Milestone's pull request.
    ShipOpen,
    /// Acceptance of a Milestone.
    Accept,
    /// Publishing a pre-release.
    Prerelease,
    /// Publishing a stable release.
    Release,
    /// Amending the envelope of an approved plan.
    Envelope,
    /// Spend past the in-flight token cap.
    Budget,
    /// Deleting content that cannot be recovered.
    Cleanup,
    /// A restore that overwrites newer state.
    Restore,
    /// Changing a memory note.
    Memory,
    /// Any other choice between paths.
    Fork,
    /// A choice recorded as a Decision.
    Decision,
    /// The login source of the Claude workers.
    Login,
    /// Opening the public web to a research job.
    Web,
}

/// How an answer reaches committed state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommittedForm {
    /// One approval row of this kind in a seal's `approvals`.
    Approval(ApprovalKind),
    /// One line of `.ea/state/decisions.jsonl`.
    DecisionLine,
    /// Nothing: the answer stays in the local log.
    LocalOnly,
}

impl Gate {
    /// Returns the `approvals` leaves a question of this gate reads when it
    /// is not `protected`: one leaf, or for a fork or decision the leaf with
    /// its window length. Release, envelope, cleanup, restore, memory,
    /// login and web read none, so no setting ever answers them.
    #[must_use]
    pub const fn leaves(self) -> &'static [&'static str] {
        match self {
            Self::Plan => &["approvals.plan"],
            Self::ShipOpen => &["approvals.ship_open"],
            Self::Accept => &["approvals.accept"],
            Self::Prerelease => &["approvals.prerelease"],
            Self::Budget => &["approvals.budget_overrun"],
            Self::Fork | Self::Decision => &["approvals.forks", "approvals.forks_window_minutes"],
            Self::Release
            | Self::Envelope
            | Self::Cleanup
            | Self::Restore
            | Self::Memory
            | Self::Login
            | Self::Web => &[],
        }
    }

    /// Returns the committed form of an answer sealed at this gate.
    ///
    /// `milestone_scoped` says whether the question's set is scoped to a
    /// Milestone; only such a fork is committed. `criterion_unmet` says
    /// whether an acceptance accepted a criterion unmet, which commits
    /// `unmet_criterion` in place of `accept`. Each flag is read by its one
    /// gate and ignored by the others.
    #[must_use]
    pub const fn committed_form(
        self,
        milestone_scoped: bool,
        criterion_unmet: bool,
    ) -> CommittedForm {
        match self {
            Self::Plan => CommittedForm::Approval(ApprovalKind::Plan),
            Self::Envelope => CommittedForm::Approval(ApprovalKind::Envelope),
            Self::ShipOpen => CommittedForm::Approval(ApprovalKind::ShipOpen),
            Self::Prerelease => CommittedForm::Approval(ApprovalKind::Prerelease),
            Self::Release => CommittedForm::Approval(ApprovalKind::Release),
            Self::Fork if milestone_scoped => CommittedForm::Approval(ApprovalKind::Fork),
            Self::Accept if criterion_unmet => {
                CommittedForm::Approval(ApprovalKind::UnmetCriterion)
            }
            Self::Accept => CommittedForm::Approval(ApprovalKind::Accept),
            Self::Decision => CommittedForm::DecisionLine,
            Self::Fork
            | Self::Budget
            | Self::Cleanup
            | Self::Restore
            | Self::Memory
            | Self::Login
            | Self::Web => CommittedForm::LocalOnly,
        }
    }
}

/// The Decision an approving answer records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionDraft {
    /// An imperative noun phrase of at most 72 characters.
    pub title: String,
    /// The decision itself, at most 1,000 characters.
    pub ruling: String,
    /// The Decisions it supersedes.
    pub supersedes: Vec<DecisionKey>,
}

/// The effect the hub runs as a job when an approving option seals; no
/// agent performs the act itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "variant", deny_unknown_fields)]
pub enum OnSeal {
    /// Apply the PlanRevision, activate its Milestone and create the
    /// Milestone branch.
    ApplyPlan {
        /// The PlanRevision to apply.
        plan: PlanRevisionKey,
    },
    /// Squash, write the seal commit, push and open the draft pull request.
    ShipOpen {
        /// The Milestone to ship.
        milestone: MilestoneKey,
    },
    /// Land the gated commit on the integration branch.
    Accept {
        /// The Milestone branch.
        branch: String,
        /// The gated commit.
        sha: String,
        /// Whether the same job publishes the pre-release.
        prerelease: bool,
    },
    /// Publish the release prepared for `version`.
    Release {
        /// The version to publish.
        version: Version,
        /// The commit the release names.
        sha: String,
    },
    /// File and apply a child PlanRevision.
    AmendEnvelope {
        /// The envelope change as a unified diff, the text the question's
        /// `diff` block shows.
        delta: String,
    },
    /// Record a Decision.
    RecordDecision {
        /// The Decision to record.
        draft: DecisionDraft,
    },
    /// Delete each listed path.
    Delete {
        /// Repository-relative paths.
        paths: Vec<String>,
    },
    /// Write `accounts.<provider>.auth = <value>` to the user file.
    SetLogin {
        /// The provider, such as `claude`.
        provider: String,
        /// The chosen option id.
        value: String,
    },
    /// Launch the next round of a skill job.
    ContinueJob {
        /// The skill job.
        job: JobKey,
        /// The round that ended blocked.
        round: u32,
    },
    /// Grant class `web` to every Run of a skill job.
    GrantWeb {
        /// The skill job.
        job: JobKey,
    },
    /// Nothing: the asker applies the sealed option id itself. A struct
    /// variant, so an extra field is refused as on every other variant.
    None {},
}

/// Who wrote an option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OptionOrigin {
    /// The asker.
    Asker,
    /// The operator, while answering.
    Operator,
}

/// What choosing an option means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OptionEffect {
    /// Grants the approval; the only effect that seals one.
    Approve,
    /// Refuses it.
    Reject,
    /// Withdraws the question and returns the note to the asker.
    Revise,
    /// Picks a path of a fork or decision.
    Choose,
}

/// How many options an answer picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Select {
    /// Exactly one.
    Single,
    /// Any number within the question's bounds.
    Multi,
}

/// Where a question is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QuestionStatus {
    /// Filed, not yet shown.
    Created,
    /// Shown and open.
    Waiting,
    /// Answered.
    Sealed,
    /// Withdrawn after a `revise` answer, or without an answer when what it
    /// asks about was replaced.
    Withdrawn,
}

/// One term the explanation expands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Term {
    /// The term as written.
    pub term: String,
    /// What it stands for.
    pub expansion: String,
}

/// Why a question matters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Explanation {
    /// One sentence, at most 240 characters.
    pub summary: String,
    /// The part that expands, Markdown of at most 4,000 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Terms the operator may not know.
    #[serde(default)]
    pub terms: Vec<Term>,
}

/// The configured value an option overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Override {
    /// The setting.
    pub setting: SettingLeaf,
    /// Its configured value.
    pub from: String,
    /// The value the option applies.
    pub to: String,
}

/// The format of a diagram block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiagramFormat {
    /// SVG source.
    Svg,
    /// Mermaid source.
    Mermaid,
}

/// One node of a tree block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TreeNode {
    /// Indent level; 0 is a root.
    pub depth: u32,
    /// The node's text.
    pub label: String,
    /// A note shown beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Presentation shown with a question or option. Display blocks are not
/// part of the decision digest, so a changed block never refuses a seal.
/// Every block has an `id`, an optional `title` and an `ascii` rendering of
/// at most 2,000 characters and 24 lines, for surfaces without rich output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayBlock {
    /// Markdown text.
    Text {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering; the hub derives it when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ascii: Option<String>,
        /// The text.
        markdown: String,
    },
    /// A table.
    Table {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering; the hub derives it when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ascii: Option<String>,
        /// Column headings.
        columns: Vec<String>,
        /// Cells, row by row.
        rows: Vec<Vec<String>>,
    },
    /// An indented tree, such as a Batch and Task graph.
    Tree {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering; the hub derives it when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ascii: Option<String>,
        /// Nodes in display order.
        nodes: Vec<TreeNode>,
    },
    /// A unified diff of one file.
    Diff {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering; the hub derives it when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ascii: Option<String>,
        /// The repository-relative path.
        path: String,
        /// The diff.
        unified: String,
    },
    /// A text wireframe, which is its own plain rendering.
    Wireframe {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The wireframe.
        ascii: String,
        /// Its width in columns, at most 100.
        width: u32,
    },
    /// A diagram, with a required plain rendering because none can be
    /// derived from its source.
    Diagram {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering.
        ascii: String,
        /// The source format.
        format: DiagramFormat,
        /// The source; SVG source holds at most 131,072 characters.
        source: String,
    },
    /// A reference to content shown elsewhere.
    Link {
        /// The block's id.
        id: String,
        /// Its title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// The plain rendering; the hub derives it when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ascii: Option<String>,
        /// A repository-relative path, a URL or an artifact digest.
        href: String,
        /// What the target holds.
        summary: String,
    },
}

impl DisplayBlock {
    fn validate(&self, subject: &str) -> Result<(), DomainError> {
        let ascii = match self {
            Self::Text { ascii, .. }
            | Self::Table { ascii, .. }
            | Self::Tree { ascii, .. }
            | Self::Diff { ascii, .. }
            | Self::Link { ascii, .. } => ascii.as_deref(),
            Self::Wireframe { ascii, width, .. } => {
                if *width > WIREFRAME_WIDTH_MAX {
                    return Err(schema_refusal(
                        subject,
                        format!(
                            "a wireframe is {width} columns wide; at most {WIREFRAME_WIDTH_MAX}"
                        ),
                    ));
                }
                Some(ascii.as_str())
            }
            Self::Diagram {
                ascii,
                format,
                source,
                ..
            } => {
                if *format == DiagramFormat::Svg {
                    at_most(subject, "an SVG source", source, SVG_MAX)?;
                }
                Some(ascii.as_str())
            }
        };
        if let Some(ascii) = ascii {
            at_most(subject, "a block's ascii", ascii, ASCII_MAX)?;
            let lines = ascii.lines().count();
            if lines > ASCII_LINES_MAX {
                return Err(schema_refusal(
                    subject,
                    format!("a block's ascii has {lines} lines; at most {ASCII_LINES_MAX}"),
                ));
            }
        }
        Ok(())
    }
}

/// One option of a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    /// The stable id an answer names, `^[a-z][a-z0-9_]{0,31}$`.
    pub id: String,
    /// How a host shows it: at most 60 characters, unique in the question,
    /// no comma.
    pub label: String,
    /// What choosing it means.
    pub effect: OptionEffect,
    /// What happens if chosen.
    pub consequence: String,
    /// What it costs.
    pub cost: String,
    /// What is lost against the other options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gives_up: Option<String>,
    /// Whether the asker recommends it; at most one per single-select
    /// question.
    pub recommended: bool,
    /// Why, in one sentence; required when `recommended`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_reason: Option<String>,
    /// The configured values it would override.
    pub overrides: Vec<Override>,
    /// What it looks like; shown by the console and the static page, never
    /// in a host dialog.
    pub display: Vec<DisplayBlock>,
    /// Who wrote it.
    pub origin: OptionOrigin,
}

/// A condition on an earlier answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    /// The question whose answer decides.
    pub question: QuestionKey,
    /// The option ids any one of which makes this question apply.
    pub any_of: Vec<String>,
}

/// What a resolution with a policy read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PolicyLayer {
    /// The value compiled into the build.
    BuiltIn,
    /// The user file.
    User,
    /// A `projects.<CODE>` table of the user file.
    Project,
    /// The repository file.
    Repository,
    /// The local file.
    Local,
}

/// The setting that answered a question: its leaf, value and the layer
/// that won. The layer stays in the local log; no committed form carries
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyAnswer {
    /// The leaf.
    pub leaf: SettingLeaf,
    /// Its effective value, never empty.
    pub value: String,
    /// The layer the value came from.
    pub layer: PolicyLayer,
}

impl PolicyAnswer {
    fn setting(&self) -> SettingAnswer {
        SettingAnswer {
            leaf: self.leaf.clone(),
            value: self.value.clone(),
        }
    }
}

/// Who sealed an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedBy {
    /// An operator, by its principal.
    Operator(OperatorKey),
    /// The gate's leaf pre-approved it.
    Policy {
        /// The sealing principal.
        principal: String,
        /// The setting that answered.
        policy: PolicyAnswer,
    },
    /// The fork window closed and the recommended option was taken.
    WindowDefault {
        /// The sealing principal.
        principal: String,
        /// The window setting.
        policy: PolicyAnswer,
    },
}

/// The wire `by` of a resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ResolutionBy {
    Operator,
    Policy,
    WindowDefault,
}

/// How an answer was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    /// Answered on its own.
    Direct,
    /// Covered by one bulk answer over the set.
    Bulk,
}

/// The surface that carried an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// The console.
    Console,
    /// `eawf question reply` in a terminal.
    Cli,
    /// The Claude Code question tool.
    ClaudeAsk,
    /// An MCP elicitation form.
    McpElicitation,
}

/// How much of the explanation the operator could see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShownExplanation {
    /// Summary and body.
    Full,
    /// The summary only.
    Summary,
    /// Nothing.
    None,
}

/// How the display blocks reached the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShownDisplay {
    /// Rendered in full.
    Full,
    /// As their ascii.
    Ascii,
    /// As a link to the static page.
    Link,
    /// Not at all.
    None,
}

/// What the operator could see when answering; recorded, never checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Shown {
    /// The explanation.
    pub explanation: ShownExplanation,
    /// The display blocks.
    pub display: ShownDisplay,
}

/// An option the operator added while answering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddedOption {
    /// `own_1` to `own_4`.
    pub id: String,
    /// The operator's label, under the rules of an authored label.
    pub label: String,
    /// The operator's note on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Proof of how a host-carried answer arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Attestation {
    /// The host harness.
    pub harness: String,
    /// Digest of the host session id.
    pub host_session_digest: Digest,
    /// The Claude Code tool call that carried the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// The MCP elicitation that carried the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    /// Digest of the answer payload.
    pub payload_digest: Digest,
    /// The outcome of comparing the payload with the transcript.
    pub transcript_check: String,
    /// Milliseconds from raising the question to the answer.
    pub raise_gap_ms: u64,
    /// The host's permission mode.
    pub permission_mode: String,
}

/// The sealed answer of one question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ResolutionWire", into = "ResolutionWire")]
pub struct Resolution {
    /// Who sealed it, with the setting that answered for a policy or window
    /// answer.
    pub by: ResolvedBy,
    /// The chosen option ids; one for a single-select question.
    pub option_ids: Vec<String>,
    /// Options the operator added; a chosen one is also in `option_ids`.
    pub added_options: Vec<AddedOption>,
    /// The free note, at most 2,000 characters.
    pub note: Option<String>,
    /// How it was given.
    pub via: Via,
    /// The surface that carried it.
    pub channel: Channel,
    /// What the operator could see.
    pub shown: Shown,
    /// Digest over the question's decision-relevant fields.
    pub decision_digest: Digest,
    /// Proof of a host-carried answer; absent for a policy or window answer.
    pub attestation: Option<Attestation>,
    /// When it sealed.
    pub at: UtcTimestamp,
}

/// The wire form of [`Resolution`]: `by`, `principal` and `policy` side by
/// side, as the record of the local log holds them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResolutionWire {
    by: ResolutionBy,
    principal: String,
    policy: Option<PolicyAnswer>,
    option_ids: Vec<String>,
    added_options: Vec<AddedOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    via: Via,
    channel: Channel,
    shown: Shown,
    decision_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attestation: Option<Attestation>,
    at: UtcTimestamp,
}

/// A resolution whose `by`, `principal` and `policy` disagree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    /// `by: operator` with a principal that is not `OP-<NNNN>`.
    #[error("an operator resolution's principal {0:?} is not an operator principal OP-<NNNN>")]
    NotOperator(String),
    /// `by: operator` with a policy.
    #[error("an operator resolution carries a policy")]
    OperatorPolicy,
    /// `by: policy` or `by: window_default` without its policy.
    #[error("a policy or window_default resolution has no policy")]
    PolicyMissing,
    /// A policy with an empty value.
    #[error("the policy value of {0} is empty")]
    PolicyValueEmpty(SettingLeaf),
}

impl TryFrom<ResolutionWire> for Resolution {
    type Error = ResolutionError;

    fn try_from(wire: ResolutionWire) -> Result<Self, Self::Error> {
        let by = match (wire.by, wire.policy) {
            (ResolutionBy::Operator, None) => ResolvedBy::Operator(
                wire.principal
                    .parse()
                    .map_err(|_| ResolutionError::NotOperator(wire.principal))?,
            ),
            (ResolutionBy::Operator, Some(_)) => return Err(ResolutionError::OperatorPolicy),
            (ResolutionBy::Policy | ResolutionBy::WindowDefault, None) => {
                return Err(ResolutionError::PolicyMissing);
            }
            (_, Some(policy)) if policy.value.is_empty() => {
                return Err(ResolutionError::PolicyValueEmpty(policy.leaf));
            }
            (ResolutionBy::Policy, Some(policy)) => ResolvedBy::Policy {
                principal: wire.principal,
                policy,
            },
            (ResolutionBy::WindowDefault, Some(policy)) => ResolvedBy::WindowDefault {
                principal: wire.principal,
                policy,
            },
        };
        Ok(Self {
            by,
            option_ids: wire.option_ids,
            added_options: wire.added_options,
            note: wire.note,
            via: wire.via,
            channel: wire.channel,
            shown: wire.shown,
            decision_digest: wire.decision_digest,
            attestation: wire.attestation,
            at: wire.at,
        })
    }
}

impl From<Resolution> for ResolutionWire {
    fn from(resolution: Resolution) -> Self {
        let (by, principal, policy) = match resolution.by {
            ResolvedBy::Operator(principal) => (ResolutionBy::Operator, principal.into(), None),
            ResolvedBy::Policy { principal, policy } => {
                (ResolutionBy::Policy, principal, Some(policy))
            }
            ResolvedBy::WindowDefault { principal, policy } => {
                (ResolutionBy::WindowDefault, principal, Some(policy))
            }
        };
        Self {
            by,
            principal,
            policy,
            option_ids: resolution.option_ids,
            added_options: resolution.added_options,
            note: resolution.note,
            via: resolution.via,
            channel: resolution.channel,
            shown: resolution.shown,
            decision_digest: resolution.decision_digest,
            attestation: resolution.attestation,
            at: resolution.at,
        }
    }
}

impl Resolution {
    /// Returns the `by` of the approval row this answer commits:
    /// `operator:<principal>`, `setting:<leaf>=<value>` for a policy answer
    /// or `window:<leaf>=<value>` for a window answer. The layer is left
    /// out.
    #[must_use]
    pub fn approval_by(&self) -> ApprovalBy {
        match &self.by {
            ResolvedBy::Operator(principal) => ApprovalBy::Operator(principal.clone()),
            ResolvedBy::Policy { policy, .. } => ApprovalBy::Setting(policy.setting()),
            ResolvedBy::WindowDefault { policy, .. } => ApprovalBy::Window(policy.setting()),
        }
    }

    /// Returns the `by` of the Decision row this answer commits, or `None`
    /// for a window answer, because no window answers a Decision. The layer
    /// is left out.
    #[must_use]
    pub fn decision_by(&self) -> Option<DecisionBy> {
        match &self.by {
            ResolvedBy::Operator(principal) => Some(DecisionBy::Operator(principal.clone())),
            ResolvedBy::Policy { policy, .. } => Some(DecisionBy::Setting(policy.setting())),
            ResolvedBy::WindowDefault { .. } => None,
        }
    }

    fn validate(&self, subject: &str, select: Select) -> Result<(), DomainError> {
        if select == Select::Single && self.option_ids.len() != 1 {
            return Err(schema_refusal(
                subject,
                format!(
                    "a single-select resolution names {} option ids; exactly 1",
                    self.option_ids.len()
                ),
            ));
        }
        if let Some(note) = &self.note {
            at_most(subject, "the resolution note", note, NOTE_MAX)?;
        }
        for added in &self.added_options {
            if !ADDED_OPTION_IDS.contains(&added.id.as_str()) {
                return Err(schema_refusal(
                    subject,
                    format!("added option id {:?} is not own_1 to own_4", added.id),
                ));
            }
            check_label(subject, &added.label)?;
            if let Some(note) = &added.note {
                at_most(subject, "an added option's note", note, NOTE_MAX)?;
            }
        }
        Ok(())
    }
}

/// One question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Question {
    /// The question's key.
    pub key: QuestionKey,
    /// Rises when the question or its options change.
    pub revision: NonZeroU32,
    /// What it asks for.
    pub kind: QuestionKind,
    /// The gate it passes.
    pub gate: Gate,
    /// `true` when neither the gate's leaf nor a window answers it.
    pub protected: bool,
    /// The Milestone, Task, Decision, setting or skill job it is about.
    pub subject_ref: Urn,
    /// The plan content digest, gated commit or release facts digest the
    /// approval is bound to.
    pub bound_digest: Option<Digest>,
    /// The chip a host shows, at most 12 characters.
    pub header: String,
    /// One sentence ending in `?`, at most 300 characters.
    pub question: String,
    /// Why it matters.
    pub explanation: Explanation,
    /// How many options an answer picks; an approval is single-select.
    pub select: Select,
    /// The fewest options a multi-select answer picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_select: Option<u32>,
    /// The most options a multi-select answer picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_select: Option<u32>,
    /// 2 to 4 authored options, then any the operator added.
    pub options: Vec<QuestionOption>,
    /// Whether the operator may add an option; never for an approval.
    pub allow_custom: bool,
    /// Whether a free note is accepted.
    #[serde(default = "allow_note_default")]
    pub allow_note: bool,
    /// Conditions on earlier answers in the set.
    pub depends_on: Vec<Dependency>,
    /// Whether a bulk answer may cover it; never for an approval.
    pub bulk_eligible: bool,
    /// Question-level blocks: a rendered plan, a digest, a delta.
    pub display: Vec<DisplayBlock>,
    /// The effect of an approving answer.
    pub on_seal: OnSeal,
    /// Where it is in its life.
    pub status: QuestionStatus,
    /// The sealed answer.
    pub resolution: Option<Resolution>,
}

const fn allow_note_default() -> bool {
    true
}

impl Question {
    /// Parses one question record.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal when `text` breaks the
    /// closed model, such as a gate or `on_seal` variant outside the closed
    /// sets, or a bound of [`Question::validate`].
    pub fn parse(text: &str) -> Result<Self, DomainError> {
        let question: Self =
            serde_json::from_str(text).map_err(|e| schema_refusal("question", e))?;
        question.validate()?;
        Ok(question)
    }

    /// Returns the leaves that may answer the question in advance: none
    /// when it is `protected`, otherwise those of its gate.
    #[must_use]
    pub const fn leaves(&self) -> &'static [&'static str] {
        if self.protected {
            &[]
        } else {
            self.gate.leaves()
        }
    }

    /// Returns the effect of the options the answer picked: `Revise` when one
    /// of them asks for a revision, else that of the first; `None` for a
    /// question without an answer and an answer without an option.
    #[must_use]
    pub fn outcome(&self) -> Option<OptionEffect> {
        let picked = &self.resolution.as_ref()?.option_ids;
        let effects = || {
            picked
                .iter()
                .filter_map(|id| self.options.iter().find(|option| option.id == *id))
                .map(|option| option.effect)
        };
        effects()
            .find(|effect| *effect == OptionEffect::Revise)
            .or_else(|| effects().next())
    }

    /// Checks the bounds the serde model cannot express.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal naming the first broken
    /// bound: a header over 12, a question over 300 characters or not
    /// ending in `?`, a summary over 240 or body over 4,000 characters,
    /// fewer than 2 or more than 4 authored options, an option id outside
    /// `^[a-z][a-z0-9_]{0,31}$` or repeated, a label over 60 characters,
    /// repeated or holding a comma, two recommended options in a
    /// single-select question, a recommended option without a reason, an
    /// approval that is multi-select, allows custom options or is
    /// bulk-eligible, a select bound on a single-select question, a display
    /// block over its limits, or a resolution that breaks its own bounds.
    pub fn validate(&self) -> Result<(), DomainError> {
        let subject = format!("question {}", self.key);
        let subject = subject.as_str();
        at_most(subject, "header", &self.header, HEADER_MAX)?;
        at_most(subject, "question", &self.question, QUESTION_MAX)?;
        if !self.question.ends_with('?') {
            return Err(schema_refusal(subject, "the question does not end in ?"));
        }
        at_most(
            subject,
            "the summary",
            &self.explanation.summary,
            SUMMARY_MAX,
        )?;
        if let Some(body) = &self.explanation.body {
            at_most(subject, "the body", body, BODY_MAX)?;
        }
        if self.kind == QuestionKind::Approval {
            if self.select == Select::Multi {
                return Err(schema_refusal(subject, "an approval is multi-select"));
            }
            if self.allow_custom {
                return Err(schema_refusal(subject, "an approval allows custom options"));
            }
            if self.bulk_eligible {
                return Err(schema_refusal(subject, "an approval is bulk-eligible"));
            }
        }
        if self.select == Select::Single && (self.min_select.is_some() || self.max_select.is_some())
        {
            return Err(schema_refusal(
                subject,
                "min_select or max_select on a single-select question",
            ));
        }
        self.validate_options(subject)?;
        for block in &self.display {
            block.validate(subject)?;
        }
        if let Some(resolution) = &self.resolution {
            resolution.validate(subject, self.select)?;
        }
        Ok(())
    }

    fn validate_options(&self, subject: &str) -> Result<(), DomainError> {
        let authored = self
            .options
            .iter()
            .filter(|option| option.origin == OptionOrigin::Asker)
            .count();
        if !AUTHORED_OPTIONS.contains(&authored) {
            return Err(schema_refusal(
                subject,
                format!("{authored} authored options; 2 to 4"),
            ));
        }
        let mut ids = BTreeSet::new();
        let mut labels = BTreeSet::new();
        for option in &self.options {
            if !is_option_id(&option.id) {
                return Err(schema_refusal(
                    subject,
                    format!("option id {:?} is not ^[a-z][a-z0-9_]{{0,31}}$", option.id),
                ));
            }
            if !ids.insert(option.id.as_str()) {
                return Err(schema_refusal(
                    subject,
                    format!("option id {:?} is repeated", option.id),
                ));
            }
            check_label(subject, &option.label)?;
            if !labels.insert(option.label.as_str()) {
                return Err(schema_refusal(
                    subject,
                    format!("label {:?} is repeated", option.label),
                ));
            }
            if option.recommended
                && option
                    .recommended_reason
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(schema_refusal(
                    subject,
                    format!("option {:?} is recommended without a reason", option.id),
                ));
            }
            for block in &option.display {
                block.validate(subject)?;
            }
        }
        let recommended = self
            .options
            .iter()
            .filter(|option| option.recommended)
            .count();
        if self.select == Select::Single && recommended > 1 {
            return Err(schema_refusal(
                subject,
                format!("{recommended} recommended options in a single-select question; at most 1"),
            ));
        }
        Ok(())
    }
}

/// Who asked a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskedBy {
    /// The asking principal.
    pub principal: String,
    /// The Run it asked from; none for a hub task.
    pub run: Option<RunKey>,
}

/// The bulk answer a set offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bulk {
    /// Whether "accept all recommended options" is offered.
    pub all_recommended: bool,
}

/// A set of questions asked together; a set of one question is the normal
/// case for an approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionSet {
    /// The set's key.
    pub key: QuestionSetKey,
    /// Rises when membership or order changes.
    pub revision: NonZeroU32,
    /// At most 72 characters.
    pub title: String,
    /// What is being decided as a whole, Markdown of at most 2,000
    /// characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro: Option<String>,
    /// The Milestone, plan, Task or skill job the set belongs to.
    pub scope_ref: Urn,
    /// Who asked.
    pub asked_by: AskedBy,
    /// 1 to 64 questions in authored order.
    pub questions: Vec<QuestionKey>,
    /// The bulk answer offered.
    pub bulk: Bulk,
}

impl QuestionSet {
    /// Parses a set record and checks it against its questions.
    ///
    /// # Errors
    ///
    /// Returns a `schema_validation_failed` refusal when `text` breaks the
    /// closed model, and the refusals of [`QuestionSet::validate`].
    pub fn parse(text: &str, questions: &[Question]) -> Result<Self, DomainError> {
        let set: Self =
            serde_json::from_str(text).map_err(|e| schema_refusal("question set", e))?;
        set.validate(questions)?;
        Ok(set)
    }

    /// Checks the set's bounds, each of its questions and the dependency
    /// graph between them.
    ///
    /// `questions` holds the set's questions in its authored order.
    ///
    /// # Errors
    ///
    /// Returns `question_set_cycle` when the `depends_on` graph has a
    /// cycle, and `schema_validation_failed` for a title over 72 or intro
    /// over 2,000 characters, 0 or more than 64 questions, a key listed
    /// twice, `questions` that are not the listed ones in order, a
    /// dependency on a question outside the set, or a refusal of
    /// [`Question::validate`].
    pub fn validate(&self, questions: &[Question]) -> Result<(), DomainError> {
        let subject = format!("question set {}", self.key);
        let subject = subject.as_str();
        at_most(subject, "title", &self.title, SET_TITLE_MAX)?;
        if let Some(intro) = &self.intro {
            at_most(subject, "intro", intro, SET_INTRO_MAX)?;
        }
        let count = self.questions.len();
        if !(1..=SET_QUESTIONS_MAX).contains(&count) {
            return Err(schema_refusal(
                subject,
                format!("{count} questions; 1 to {SET_QUESTIONS_MAX}"),
            ));
        }
        let index: HashMap<&QuestionKey, usize> = self
            .questions
            .iter()
            .enumerate()
            .map(|(at, key)| (key, at))
            .collect();
        if index.len() != count {
            return Err(schema_refusal(subject, "a question key is listed twice"));
        }
        if !questions.iter().map(|q| &q.key).eq(self.questions.iter()) {
            return Err(schema_refusal(
                subject,
                "the questions given are not the set's questions in order",
            ));
        }
        let mut edges = vec![Vec::new(); count];
        for (at, question) in questions.iter().enumerate() {
            question.validate()?;
            for dependency in &question.depends_on {
                let Some(&target) = index.get(&dependency.question) else {
                    return Err(schema_refusal(
                        subject,
                        format!(
                            "{} depends on {}, which is not in the set",
                            question.key, dependency.question
                        ),
                    ));
                };
                edges[at].push(target);
            }
        }
        match find_cycle(&edges) {
            Some(cycle) => Err(self.cycle_refusal(&cycle)),
            None => Ok(()),
        }
    }

    fn cycle_refusal(&self, cycle: &[usize]) -> DomainError {
        let path: Vec<String> = cycle
            .iter()
            .map(|&at| self.questions[at].to_string())
            .collect();
        DomainError {
            code: ErrorCode::QuestionSetCycle,
            message: format!("question_set_cycle: {}", path.join(" -> ")),
            entity_ref: Some(self.key.to_string()),
            guard: None,
            remediation:
                "remove a depends_on entry so no question depends on itself through others"
                    .to_owned(),
        }
    }
}

/// The notice the login question shows word for word as its explanation.
pub const LOGIN_NOTICE: &str = "Claude workers that Eä starts run Anthropic's own Claude Code program on this machine. On your plan they use a one-year token that you make with claude setup-token and give to Eä with eawf setup --claude-token. Eä keeps it in a file only you can read and passes it to Claude workers and nothing else. Eä never reads the login of your own Claude Code.

Anthropic allows the unmodified program on your own plan: \"Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription\".

Anthropic tells products built on its Agent SDK, which Eä workers use by default, to use API keys: \"Unless previously approved, Anthropic does not allow third party developers to offer claude.ai login or rate limits for their products, including agents built on the Claude Agent SDK. Use the API key authentication methods described in the Quickstart instead.\"

On a plan login, worker use counts against the same plan limits as your own Claude Code sessions. In 2026 Anthropic announced that this use would be billed apart from plan limits, then paused that change. It is paused, not cancelled. Anthropic says it may enforce its rules without prior notice.

Change this answer later with eawf config set --user accounts.claude.auth followed by one of the words subscription, api_key and none.";

/// What the plan login option shows: the legal page's terms for a plan
/// login and the driver that keeps to them.
pub const PLAN_LOGIN_NOTICE: &str = "Anthropic's Claude Code legal page (https://code.claude.com/docs/en/legal-and-compliance) says products built on the Agent SDK should use API-key authentication and does not permit routing requests through Free, Pro, Max or Ultra plan credentials on users' behalf, while it does not prevent an end user from signing in to the unmodified Claude Code binary with their own subscription.

Plan B is providers.claude.driver = cli: Claude workers then run claude -p on the unmodified Claude Code program in place of the Agent SDK. Set it with: eawf config set --user providers.claude.driver cli";

/// How the login question is answered, shown as the intro of its set. The
/// question's key is not known before the hub opens it, so this names the
/// command that prints the ones to copy.
const LOGIN_REPLY: &str = "Answer in your own terminal: eawf question list prints one command for each of the options subscription, api_key and none.";

/// The setting the login question answers.
const LOGIN_SETTING: &str = "accounts.claude.auth";

/// Returns the login question as a set of one question, for the hub to
/// open with fresh keys: three options, none recommended, answered by no
/// setting, with [`LOGIN_NOTICE`] and the line naming `auth_method`, the
/// `authMethod` that `claude auth status` printed. The `SetLogin` value is
/// left empty, because the sealed option's id fills it.
///
/// # Errors
///
/// Returns a `schema_validation_failed` refusal when the line naming
/// `auth_method` is longer than a display block's plain rendering holds.
pub fn login_question(auth_method: &str) -> Result<(QuestionSet, Question), DomainError> {
    let subject = "the login question";
    let refuse = |error: crate::keys::KeyError| schema_refusal(subject, error);
    let key: QuestionKey = "ACT-0001".parse().map_err(refuse)?;
    let setting = Urn::new(crate::urn::UrnTarget::Setting(
        LOGIN_SETTING.parse().map_err(refuse)?,
    ))
    .map_err(|error| schema_refusal(subject, error))?;
    let option =
        |id: &str, label: &str, consequence: &str, cost: &str, gives_up: &str| QuestionOption {
            id: id.to_owned(),
            label: label.to_owned(),
            effect: OptionEffect::Choose,
            consequence: consequence.to_owned(),
            cost: cost.to_owned(),
            gives_up: Some(gives_up.to_owned()),
            recommended: false,
            recommended_reason: None,
            overrides: Vec::new(),
            display: Vec::new(),
            origin: OptionOrigin::Asker,
        };
    let mut subscription = option(
        "subscription",
        "Use my plan login",
        "Claude workers run on the one-year token you make with claude setup-token",
        "counts against the plan's limits; the account risk of the notice",
        "worker use kept apart from the operator's own sessions",
    );
    subscription.display.push(DisplayBlock::Text {
        id: "plan_login".to_owned(),
        title: None,
        ascii: None,
        markdown: PLAN_LOGIN_NOTICE.to_owned(),
    });
    let signed_in = format!("Claude Code on this machine is signed in with: {auth_method}");
    let question = Question {
        key: key.clone(),
        revision: NonZeroU32::MIN,
        kind: QuestionKind::Fork,
        gate: Gate::Login,
        protected: true,
        subject_ref: setting.clone(),
        bound_digest: None,
        header: "Claude login".to_owned(),
        question: "Who pays for the Claude workers that Eä starts on this machine?".to_owned(),
        explanation: Explanation {
            summary: "Eä starts no Claude worker until you choose.".to_owned(),
            body: Some(LOGIN_NOTICE.to_owned()),
            terms: Vec::new(),
        },
        select: Select::Single,
        min_select: None,
        max_select: None,
        options: vec![
            subscription,
            option(
                "api_key",
                "Use an API key",
                "Claude workers run on ANTHROPIC_API_KEY",
                "pay per token, or the plan's monthly API credits",
                "plan usage for workers",
            ),
            option(
                "none",
                "No Claude workers",
                "the hub starts no Claude worker; Claude Tasks run in the operator's own session",
                "the operator's session time",
                "unattended Claude Runs",
            ),
        ],
        allow_custom: false,
        allow_note: true,
        depends_on: Vec::new(),
        bulk_eligible: false,
        display: vec![DisplayBlock::Text {
            id: "signed_in".to_owned(),
            title: None,
            ascii: Some(signed_in.clone()),
            markdown: signed_in,
        }],
        on_seal: OnSeal::SetLogin {
            provider: "claude".to_owned(),
            value: String::new(),
        },
        status: QuestionStatus::Waiting,
        resolution: None,
    };
    let set = QuestionSet {
        key: "QSET-0001".parse().map_err(refuse)?,
        revision: NonZeroU32::MIN,
        title: "Choose the Claude login".to_owned(),
        intro: Some(LOGIN_REPLY.to_owned()),
        scope_ref: setting,
        asked_by: AskedBy {
            principal: "hub".to_owned(),
            run: None,
        },
        questions: vec![key],
        bulk: Bulk {
            all_recommended: false,
        },
    };
    set.validate(std::slice::from_ref(&question))?;
    Ok((set, question))
}

/// Everything the approval of a plan changes, as the rows its apply writes.
#[derive(Debug, Clone, Copy)]
pub struct PlanChange<'a> {
    /// The applied plan it takes the place of; `None` for a first plan.
    pub supersedes: Option<&'a PlanRevisionKey>,
    /// The Milestone as the apply leaves it.
    pub milestone: &'a MilestoneRow,
    /// Whether a first plan takes over a Milestone that is there already.
    pub adopted: bool,
    /// The Batches it files, in plan order.
    pub batches: &'a [BatchRow],
    /// The Tasks it files, in the order of the apply.
    pub tasks: &'a [TaskRow],
    /// Those of `tasks` that are DRAFT Tasks already.
    pub promoted: &'a [TaskKey],
    /// The Tasks it moves to CANCELLED.
    pub cancelled: &'a [TaskKey],
    /// The Batches that `cancelled` leaves without a Task, which move to
    /// CANCELLED too.
    pub emptied: &'a [BatchKey],
    /// Those of `batches` that the Milestone has already, without a Task.
    pub adopted_batches: &'a [BatchKey],
    /// The other Batches the Milestone has and keeps.
    pub kept: &'a [BatchRow],
    /// Whether other plans are open for the Milestone, which it supersedes.
    pub rivals: bool,
}

/// Returns the plan question of `proposal` as a set of one question, for the
/// hub to open with fresh keys: approve, revise or cancel, none recommended,
/// answered by no setting and no bulk answer. It shows `change`, what the
/// approval does, as a tree: the Milestone, the Batches, each with its
/// Tasks, what is cancelled, and the Batches the Milestone has already. It
/// is bound to `digest`, the digest of `proposal`. `next_parent` is the
/// revision a child submitted after a `revise` answer names as its parent.
///
/// # Errors
///
/// Returns `schema_validation_failed` for a Task of `change` that is in
/// none of its Batches, as the tree could not show it, and the refusals of
/// [`QuestionSet::validate`].
pub fn plan_question(
    proposal: &PlanRevisionProposal,
    digest: Digest,
    next_parent: &PlanRevisionKey,
    change: &PlanChange<'_>,
) -> Result<(QuestionSet, Question), DomainError> {
    let nodes = plan_tree(proposal, change)?;
    let refuse = |error: crate::keys::KeyError| schema_refusal("the plan question", error);
    let key: QuestionKey = "ACT-0001".parse().map_err(refuse)?;
    let plan = &proposal.key;
    let body = &proposal.body;
    let milestone = &body.milestone.key;
    let mut gets = format!(
        "{} and {}",
        counted(change.batches.len(), "Batch", "Batches"),
        counted(change.tasks.len(), "Task", "Tasks")
    );
    if !change.cancelled.is_empty() {
        let dropped = counted(change.cancelled.len(), "Task", "Tasks");
        gets = format!("{gets}, and drops {dropped}");
    }
    if !change.kept.is_empty() {
        let kept = counted(change.kept.len(), "Batch", "Batches");
        gets = format!("{gets}; it has {kept} already");
    }
    // Said in the options and not in the tree: the hub refuses an approval
    // whose tree changed, and a plan submitted later must not cause that.
    let (approve_rivals, cancel_rivals) = if change.rivals {
        (
            format!("; every other open plan of {milestone} is SUPERSEDED"),
            ", which supersedes every other open plan of it",
        )
    } else {
        (String::new(), "")
    };
    let option = |id: &str, label: &str, effect, consequence: String, cost: &str| QuestionOption {
        id: id.to_owned(),
        label: label.to_owned(),
        effect,
        consequence,
        cost: cost.to_owned(),
        gives_up: None,
        recommended: false,
        recommended_reason: None,
        overrides: Vec::new(),
        display: Vec::new(),
        origin: OptionOrigin::Asker,
    };
    let question = Question {
        key: key.clone(),
        revision: NonZeroU32::MIN,
        kind: QuestionKind::Approval,
        gate: Gate::Plan,
        protected: true,
        subject_ref: body.milestone_urn.clone(),
        bound_digest: Some(digest),
        header: "Plan".to_owned(),
        question: format!("Approve {plan} and apply it to {milestone}?"),
        explanation: Explanation {
            summary: format!(
                "Once approved, {milestone} is ACTIVE and gets {gets}. eawf plan show {plan} prints the intents, criteria and gate commands."
            ),
            body: Some(outcome_shown(&body.milestone.outcome, plan)),
            terms: Vec::new(),
        },
        select: Select::Single,
        min_select: None,
        max_select: None,
        options: vec![
            option(
                "approve",
                "Approve and apply",
                OptionEffect::Approve,
                format!(
                    "the hub applies {plan} at once: {milestone} is ACTIVE and gets {gets}{approve_rivals}"
                ),
                "the work of the Tasks shown",
            ),
            option(
                "revise",
                "Ask for changes",
                OptionEffect::Revise,
                format!(
                    "the question is withdrawn with your note, and nothing is applied; the planner submits a new plan that names {next_parent} as its parent"
                ),
                "one more plan and one more question; needs a note",
            ),
            option(
                "cancel",
                "Cancel the plan",
                OptionEffect::Reject,
                format!(
                    "{plan} is SUPERSEDED and never applied, and {milestone}, with its PLANNED Batches, is CANCELLED if it is PLANNED{cancel_rivals}"
                ),
                "the plan is lost",
            ),
        ],
        allow_custom: false,
        allow_note: true,
        depends_on: Vec::new(),
        bulk_eligible: false,
        display: vec![DisplayBlock::Tree {
            id: "plan".to_owned(),
            title: Some(format!("{plan} for {milestone}")),
            ascii: None,
            nodes,
        }],
        on_seal: OnSeal::ApplyPlan { plan: plan.clone() },
        status: QuestionStatus::Waiting,
        resolution: None,
    };
    let set = QuestionSet {
        key: "QSET-0001".parse().map_err(refuse)?,
        revision: NonZeroU32::MIN,
        title: format!("Approve {plan} for {milestone}"),
        intro: None,
        scope_ref: body.milestone_urn.clone(),
        asked_by: AskedBy {
            principal: proposal.author.principal_id.clone(),
            run: None,
        },
        questions: vec![key],
        bulk: Bulk {
            all_recommended: false,
        },
    };
    set.validate(std::slice::from_ref(&question))?;
    Ok((set, question))
}

/// `outcome`, that of the Milestone `plan` is for, as the body of the plan
/// question: one over the length a body takes is cut and says so.
fn outcome_shown(outcome: &str, plan: &PlanRevisionKey) -> String {
    if outcome.chars().count() <= BODY_MAX {
        return outcome.to_owned();
    }
    let note = format!("\n[cut here: eawf plan show {plan} prints the whole outcome]");
    let kept = BODY_MAX - note.chars().count();
    outcome.chars().take(kept).chain(note.chars()).collect()
}

/// The nodes of the tree that shows `change`, the apply of `proposal`: the
/// Milestone, each Batch with its Tasks below it, the Tasks and the Batches
/// it cancels, then the other Batches of the Milestone.
///
/// # Errors
///
/// Returns `schema_validation_failed` for a Task in none of the Batches.
fn plan_tree(
    proposal: &PlanRevisionProposal,
    change: &PlanChange<'_>,
) -> Result<Vec<TreeNode>, DomainError> {
    let titled = |key: &str, title: &str| {
        if title == key {
            key.to_owned()
        } else {
            format!("{key} {title}")
        }
    };
    let batch_label = |batch: &BatchRow| {
        let key = batch.key.as_str();
        titled(key, batch.title.as_deref().unwrap_or(key))
    };
    let node = |depth: u32, label: String, note: Option<String>| TreeNode { depth, label, note };
    let in_batch = |task: &TaskRow, batch: &BatchRow| task.batch.as_ref() == Some(&batch.key);
    if let Some(lost) = change
        .tasks
        .iter()
        .find(|task| !change.batches.iter().any(|batch| in_batch(task, batch)))
    {
        return Err(schema_refusal(
            proposal.key.as_str(),
            format!(
                "{} is in no Batch of the plan, so the plan question cannot show it",
                lost.key
            ),
        ));
    }
    let milestone = change.milestone;
    let becomes = match change.supersedes {
        Some(parent) => format!("its own fields stay as they are; {parent} is SUPERSEDED"),
        None if change.adopted => format!(
            "is there already; becomes ACTIVE under {} on the branch then checked out, with the title and description of the plan",
            milestone.track
        ),
        None => format!(
            "new; becomes ACTIVE under {} on the branch then checked out",
            milestone.track
        ),
    };
    let mut nodes = vec![node(
        0,
        titled(milestone.key.as_str(), &milestone.title),
        Some(becomes),
    )];
    for batch in change.batches {
        let replaces = change
            .adopted_batches
            .contains(&batch.key)
            .then(|| "replaces the Batch of this key".to_owned());
        nodes.push(node(0, batch_label(batch), replaces));
        let tasks = change.tasks.iter().filter(|task| in_batch(task, batch));
        nodes.extend(tasks.map(|task| {
            let promoted = change.promoted.contains(&task.key);
            node(
                1,
                titled(task.key.as_str(), &task.title),
                Some(task_note(task, promoted)),
            )
        }));
    }
    if !change.cancelled.is_empty() {
        nodes.push(node(0, "Dropped Tasks".to_owned(), None));
        nodes.extend(change.cancelled.iter().map(|key| {
            let mut drops = proposal.body.dropped_tasks.iter();
            let reason = drops.find(|dropped| dropped.task_ref.key() == key);
            node(
                1,
                key.to_string(),
                reason.map(|dropped| dropped.reason.clone()),
            )
        }));
    }
    if !change.emptied.is_empty() {
        nodes.push(node(0, "Batches cancelled with them".to_owned(), None));
        nodes.extend(
            change
                .emptied
                .iter()
                .map(|key| node(1, key.to_string(), None)),
        );
    }
    if !change.kept.is_empty() {
        nodes.push(node(0, "Batches it has already".to_owned(), None));
        let kept = change.kept.iter();
        nodes.extend(kept.map(|batch| node(1, batch_label(batch), None)));
    }
    Ok(nodes)
}

/// The note beside `task` in the tree: its effort, the Tasks it needs, the
/// paths it claims, how many criteria and gates it gets, whether it runs
/// alone, and whether it is `promoted` from a DRAFT.
fn task_note(task: &TaskRow, promoted: bool) -> String {
    let effort = match task.effort_bucket {
        Some(EffortBucket::Xs) => "effort XS",
        Some(EffortBucket::S) => "effort S",
        Some(EffortBucket::M) => "effort M",
        Some(EffortBucket::L) => "effort L",
        Some(EffortBucket::Xl) => "effort XL",
        None => "no effort",
    };
    let needed: Vec<&str> = task.depends_on.iter().map(TaskKey::as_str).collect();
    let needs = if needed.is_empty() {
        "needs no Task".to_owned()
    } else {
        format!("needs {}", needed.join(", "))
    };
    let claimed: Vec<&str> = task.write_claims.iter().map(RepoPath::as_str).collect();
    let claims = if claimed.is_empty() {
        "claims no path".to_owned()
    } else {
        format!("claims {}", claimed.join(", "))
    };
    let mut parts = vec![
        effort.to_owned(),
        needs,
        claims,
        counted(task.criteria.len(), "criterion", "criteria"),
        counted(task.gates.len(), "gate", "gates"),
    ];
    if task.exclusive {
        parts.push("runs alone in its Milestone".to_owned());
    }
    if promoted {
        parts.push("replaces the DRAFT of this key".to_owned());
    }
    parts.join("; ")
}

/// `count` with its unit, in the singular for one.
fn counted(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// Returns one cycle of the graph as node indices, first node repeated at
/// the end, or `None` when the graph is acyclic.
fn find_cycle(edges: &[Vec<usize>]) -> Option<Vec<usize>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        New,
        OnPath,
        Done,
    }
    fn visit(
        node: usize,
        edges: &[Vec<usize>],
        marks: &mut [Mark],
        path: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        marks[node] = Mark::OnPath;
        path.push(node);
        for &next in &edges[node] {
            match marks[next] {
                Mark::OnPath => {
                    let start = path.iter().position(|&n| n == next).unwrap_or(0);
                    let mut cycle = path[start..].to_vec();
                    cycle.push(next);
                    return Some(cycle);
                }
                Mark::New => {
                    if let Some(cycle) = visit(next, edges, marks, path) {
                        return Some(cycle);
                    }
                }
                Mark::Done => {}
            }
        }
        path.pop();
        marks[node] = Mark::Done;
        None
    }
    let mut marks = vec![Mark::New; edges.len()];
    let mut path = Vec::new();
    (0..edges.len()).find_map(|node| {
        if marks[node] == Mark::New {
            visit(node, edges, &mut marks, &mut path)
        } else {
            None
        }
    })
}

fn is_option_id(id: &str) -> bool {
    id.len() <= OPTION_ID_MAX
        && id.as_bytes().split_first().is_some_and(|(first, rest)| {
            first.is_ascii_lowercase()
                && rest
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        })
}

fn check_label(subject: &str, label: &str) -> Result<(), DomainError> {
    at_most(subject, "a label", label, LABEL_MAX)?;
    if label.contains(',') {
        return Err(schema_refusal(
            subject,
            format!("label {label:?} holds a comma"),
        ));
    }
    Ok(())
}

/// Refuses `text` when it has more than `max` characters.
fn at_most(subject: &str, field: &str, text: &str, max: usize) -> Result<(), DomainError> {
    let count = text.chars().count();
    if count > max {
        Err(schema_refusal(
            subject,
            format!("{field} has {count} characters; at most {max}"),
        ))
    } else {
        Ok(())
    }
}
