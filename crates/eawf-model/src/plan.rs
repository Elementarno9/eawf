//! The PlanRevision body as a planner submits it, and the one plan check
//! that reports every plan-time refusal of a proposal.
//!
//! The models are the 0.7.4 submission ported field for field, so a 0.7.4
//! proposal parses and serialises back unchanged. Four fields are added:
//! `cwd` and `dry_run` on [`SubmitPlanParams`], and `kind` and `gates` on
//! [`PlannedTask`]. Every object refuses a field it does not declare.
//!
//! A field 0.7.4 leaves out of its dump while unset is skipped the same way
//! here, and every other field is always written, `null` included, so the
//! serialised body matches the 0.7.4 dump key for key.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{DomainError, ErrorCode};
use crate::keys::{MilestoneKey, PlanRevisionKey, TaskKey};
use crate::kind::DeclaredKind;
use crate::urn::{Urn, UrnError};

/// The guard name of the refusal of a criterion that binds no gate.
pub const UNGATED_CRITERION: &str = "ungated_criterion";

/// The guard name of the refusal of a criterion that waives its gate.
pub const WAIVED_CRITERION: &str = "waived_criterion";

/// The guard name of the refusal of a gate id no gate of the Task declares.
pub const UNRESOLVED_GATE: &str = "unresolved_gate";

/// The guard name of the refusal of a criterion that names a Batch, or a
/// Task of another Batch, of the same plan.
pub const SCOPE_MISMATCH: &str = "scope_mismatch";

/// The guard name of the refusal of a Task with more criteria than
/// [`MAX_CRITERIA_PER_TASK`].
pub const COMPLEXITY_CEILING: &str = "complexity_ceiling";

/// The most criteria one Task may carry; a Task over it is split.
pub const MAX_CRITERIA_PER_TASK: usize = 8;

/// The parameters of `planning.plan_revision.submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitPlanParams {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The proposal the planner emitted.
    pub proposal: PlanRevisionProposal,
    /// Who asked, as a principal key such as `EAWF-PLANNER`.
    pub actor: String,
    /// The client's name for this request.
    pub idempotency_key: String,
    /// Run every plan rule and write nothing: no record, no event and no
    /// idempotency entry.
    #[serde(default)]
    pub dry_run: bool,
}

/// The parameters of `planning.plan_revision.approve`. The digest is
/// absent by construction: the hub computes it from the stored body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovePlanParams {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The PlanRevision to approve.
    pub key: PlanRevisionKey,
    /// The revision of the PlanRevision the sender read.
    pub expected_revision: u64,
    /// The client's name for this request.
    pub idempotency_key: String,
}

/// The parameters of `planning.plan_revision.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyPlanParams {
    /// The absolute working directory of the client: the repository
    /// selector.
    pub cwd: PathBuf,
    /// The PlanRevision to apply.
    pub key: PlanRevisionKey,
    /// The revision of the PlanRevision the sender read.
    pub expected_revision: u64,
    /// The client's name for this request.
    pub idempotency_key: String,
}

/// The create document one planner submits. Status, digest, bindings and
/// approval are absent: the hub observes them when it records the revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanRevisionProposal {
    /// The key the revision is filed under.
    pub key: PlanRevisionKey,
    /// Who emitted the proposal.
    pub author: OwnerPrincipal,
    /// What an apply of it would materialise.
    pub body: PlanBody,
    /// The revision this one repairs, when it repairs one.
    pub parent_key: Option<PlanRevisionKey>,
}

/// Who owns something: a principal kind and its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerPrincipal {
    /// The kind of principal.
    pub principal_kind: PrincipalKind,
    /// The principal's key, such as `EAWF-PLANNER`.
    pub principal_id: String,
}

/// The kind of an [`OwnerPrincipal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    /// A person at a terminal.
    Operator,
    /// A group of people.
    Team,
    /// A machine principal, such as a planner.
    Service,
}

/// Everything one apply materialises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanBody {
    /// The Milestone the plan creates.
    pub milestone_urn: Urn,
    /// The Milestone's create document.
    pub milestone: MilestoneCreateSpec,
    /// The Batches the plan creates.
    pub batches: Vec<PlannedBatch>,
    /// The Tasks the plan creates.
    pub tasks: Vec<PlannedTask>,
    /// Provenance edges to promoted findings; never work.
    #[serde(default)]
    pub citations: Vec<CampaignCitation>,
    /// The units of design intent the plan covers.
    #[serde(default)]
    pub source_atoms: Vec<SourceAtom>,
    /// The source atoms the plan leaves unmapped on purpose.
    #[serde(default)]
    pub dropped_atoms: Vec<DroppedAtom>,
    /// The new surfaces the plan introduces, with their producers.
    #[serde(default)]
    pub new_surfaces: Vec<SurfaceProducerRef>,
    /// The parent revision's Tasks this repair no longer creates.
    #[serde(default)]
    pub dropped_tasks: Vec<DroppedTask>,
}

/// The create document of a Milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneCreateSpec {
    /// The Milestone's key.
    pub key: MilestoneKey,
    /// The Track that leads the Milestone.
    pub primary_track_ref: Urn,
    /// The Tracks that contribute to it.
    #[serde(default)]
    pub contributing_track_refs: Vec<Urn>,
    /// The Milestone's title.
    pub title: String,
    /// The long-form purpose.
    pub description: Option<String>,
    /// What is true once the Milestone is accepted.
    pub outcome: String,
    /// The effort the Milestone is worth.
    pub appetite: Appetite,
    /// The calendar day the Milestone is aimed at, as `YYYY-MM-DD`.
    pub target_date: Option<String>,
    /// What the Milestone does not do.
    pub exclusions: Vec<String>,
    /// The steps that demonstrate the outcome, in order.
    pub acceptance_journey: Vec<AcceptanceStep>,
    /// The Batches that must close before acceptance.
    #[serde(default)]
    pub required_batch_refs: Vec<Urn>,
}

/// A Milestone appetite: an effort bucket or a stretch of calendar time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Appetite {
    /// An effort bucket, written as its plain name.
    Bucket(EffortBucket),
    /// A duration, written as an object.
    Duration(DurationBudget),
}

/// An effort size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum EffortBucket {
    /// Extra small.
    #[serde(rename = "XS")]
    Xs,
    /// Small.
    S,
    /// Medium.
    M,
    /// Large.
    L,
    /// Extra large.
    #[serde(rename = "XL")]
    Xl,
}

impl EffortBucket {
    /// Returns how many effort units the size `bucket` stands for. One unit is
    /// 30 minutes of a worker at work. A Task without a size counts as `M`.
    #[must_use]
    pub const fn units(bucket: Option<Self>) -> f64 {
        match bucket {
            Some(Self::Xs) => 0.5,
            Some(Self::S) => 2.0,
            Some(Self::M) | None => 6.0,
            Some(Self::L) => 16.0,
            Some(Self::Xl) => 32.0,
        }
    }
}

/// An appetite as a bounded stretch of calendar time, in the unit declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DurationBudget {
    /// Always `duration`.
    pub budget_kind: BudgetKind,
    /// How many units.
    pub amount: NonZeroU32,
    /// The unit of `amount`.
    pub unit: DurationUnit,
}

/// The `budget_kind` of a [`DurationBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    /// A calendar duration.
    Duration,
}

/// The unit of a [`DurationBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DurationUnit {
    /// Hours.
    Hours,
    /// Days.
    Days,
    /// Weeks.
    Weeks,
}

/// One step of the journey that demonstrates a Milestone's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceStep {
    /// The step id, such as `AS-01`.
    pub step_id: String,
    /// Who performs the step.
    pub actor: AcceptanceActor,
    /// What is done.
    pub action: String,
    /// What is seen when it works.
    pub expected_observation: String,
    /// The kinds of proof the step yields.
    pub evidence_kinds: Vec<EvidenceKind>,
    /// Whether the step counts toward a required acceptance gate.
    #[serde(default = "yes")]
    pub required: bool,
}

/// Who performs an [`AcceptanceStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceActor {
    /// A person at a terminal.
    Operator,
    /// eawf itself.
    System,
}

/// A kind of proof an [`AcceptanceStep`] yields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// An audit.
    Audit,
    /// An artifact.
    Artifact,
    /// A Decision.
    Decision,
    /// A store record.
    StoreRecord,
    /// An external http(s) URL.
    ExternalUrl,
}

/// One Batch an apply materialises, in one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedBatch {
    /// The Batch the apply creates.
    pub urn: Urn,
    /// The repository it integrates into, as 0.7.4 spells it, such as
    /// `eawf://ABC/repository/ABC`.
    pub repository_ref: String,
    /// What the Batch delivers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One Task an apply materialises inside one Batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedTask {
    /// The Task the apply creates.
    pub urn: TaskUrn,
    /// The Batch it belongs to.
    pub batch_ref: Urn,
    /// How it orders against its siblings.
    pub priority: TaskPriority,
    /// What the Task is for.
    pub intent: String,
    /// Its success criteria.
    pub criteria: Vec<CriterionSpec>,
    /// The Tasks this one must not start ahead of.
    #[serde(default)]
    pub depends_on: Vec<TaskUrn>,
    /// The repository paths the Task intends to write.
    #[serde(default)]
    pub write_claims: Vec<String>,
    /// The purpose the Task is planned to run under.
    pub run_purpose: Option<RunPurpose>,
    /// Whether the Task's Run holds the only leased workspace.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exclusive: bool,
    /// The short name the Task is shown by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The long-form purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The agent role the Task is sized for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<TaskRole>,
    /// The effort the Task is sized at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<EffortBucket>,
    /// The Task kind as written. [`check`] resolves it, because the
    /// refusal of an unknown kind names the Task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The gates the Task's criteria may name in `gate_ids`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<PlannedGate>,
}

/// How a Task orders against its siblings; never over a dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum TaskPriority {
    /// Highest.
    P0,
    /// High.
    P1,
    /// Normal.
    P2,
    /// Low.
    P3,
}

/// What a Run is executed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunPurpose {
    /// Change code.
    Implement,
    /// Land work on the integration branch.
    Integrate,
    /// Repair a defect.
    Repair,
    /// Review a change.
    Review,
    /// Audit a change.
    Audit,
    /// Study a question.
    Research,
    /// Write a plan.
    Plan,
    /// Watch without changing anything.
    Observe,
}

/// The agent role a Task is sized for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum TaskRole {
    /// Implements the Task.
    Executor,
    /// Audits the Task.
    Auditor,
    /// Researches the Task.
    Researcher,
    /// Brings domain knowledge to the Task.
    DomainSpecialist,
}

/// A gate a Task declares: the command whose exit status proves the
/// criteria that name its id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedGate {
    /// The id criteria list in `gate_ids`, unique inside its Task.
    pub id: String,
    /// The command line, program first, such as `just test -p eawf-model`.
    pub argv: Vec<String>,
}

/// One success criterion of a Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CriterionSpec {
    /// The criterion id, unique inside its Task.
    pub id: String,
    /// What must hold.
    pub text: String,
    /// The criterion's category, such as `behavioral`.
    pub kind: String,
    /// How the criterion is scored.
    pub acceptance_style: AcceptanceStyle,
    /// How the criterion is proved.
    pub evidence_kind: CriterionEvidenceKind,
    /// The ids of the Task's gates that prove the criterion.
    #[serde(default)]
    pub gate_ids: Vec<String>,
    /// Whether the criterion must pass.
    #[serde(default = "yes")]
    pub required: bool,
    /// Why the criterion's gate should be skipped. No gate is: a plan that
    /// states a reason is refused, and only one an earlier pre-release
    /// stored holds it.
    pub waiver_reason: Option<String>,
    /// The product-quality characteristic the criterion targets.
    pub quality_dimension: QualityDimension,
    /// The signal a reader observes, naming the gate command.
    pub measurable_signal: String,
    /// The typed response clause.
    pub response: Option<ResponseClause>,
    /// The oracle tier, computed by the hub and never authored.
    pub oracle_tier: Option<OracleTier>,
    /// Whether the criterion's subject was measured, assumed or accepted
    /// as a risk.
    #[serde(default)]
    pub grounding: CriterionGrounding,
    /// The measured contracts a `measured` grade cites.
    #[serde(default)]
    pub contract_refs: Vec<String>,
    /// The Decision an `accepted-risk` grade cites.
    pub accepted_risk_decision_ref: Option<String>,
}

impl CriterionSpec {
    /// Classifies the criterion's `gate_ids` against the gates its Task
    /// declares. An empty list is [`GateCoverage::Ungated`] whatever the
    /// Task declares: a criterion with no gate is never satisfied by one.
    #[must_use]
    pub fn gate_coverage<'a>(&'a self, declared: &[PlannedGate]) -> GateCoverage<'a> {
        if self.gate_ids.is_empty() {
            return GateCoverage::Ungated;
        }
        let unresolved: Vec<&str> = self
            .gate_ids
            .iter()
            .filter(|id| !declared.iter().any(|gate| gate.id == **id))
            .map(String::as_str)
            .collect();
        if unresolved.is_empty() {
            GateCoverage::Resolved
        } else {
            GateCoverage::Unresolved(unresolved)
        }
    }
}

/// How a criterion's `gate_ids` meet the gates its Task declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateCoverage<'a> {
    /// The criterion names no gate.
    Ungated,
    /// Every id names a declared gate.
    Resolved,
    /// These ids name no declared gate, in `gate_ids` order.
    Unresolved(Vec<&'a str>),
}

/// How a criterion is scored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceStyle {
    /// Pass or fail.
    Binary,
    /// A score the gate machinery thresholds.
    Graded,
}

/// How a criterion is proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CriterionEvidenceKind {
    /// By running its gates.
    Deterministic,
    /// By a jury's judgment.
    Jury,
    /// By a principal's attestation; it binds no gate.
    Attested,
    /// By running its gates over a rendered artifact.
    RenderedRun,
}

/// The ISO 25010:2023 product-quality characteristic a criterion targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualityDimension {
    /// Functional suitability.
    FunctionalSuitability,
    /// Performance efficiency.
    PerformanceEfficiency,
    /// Interaction capability.
    InteractionCapability,
    /// Reliability.
    Reliability,
    /// Security.
    Security,
    /// Operability, kept so 0.7.4 rows still parse.
    Operability,
    /// Compatibility.
    Compatibility,
    /// Maintainability.
    Maintainability,
    /// Flexibility.
    Flexibility,
    /// Safety.
    Safety,
}

/// The typed `shall <response>` clause of a criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResponseClause {
    /// The verb the clause asserts.
    pub observe: ObserveVerb,
    /// What is observed.
    pub object: String,
    /// Where the proof is observed.
    pub locus: ProofLocus,
    /// The expected value, when one applies.
    pub expected: Option<String>,
    /// Whether one witness or every input proves the clause.
    #[serde(default)]
    pub quantifier: Quantifier,
    /// The gate kind that proves the clause, such as `command_exit_zero`.
    pub gate_ref: Option<String>,
    /// Why only a jury can judge the clause; set exactly when `observe` is
    /// `judged`.
    pub jury_reason: Option<String>,
}

/// The verb a [`ResponseClause`] asserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObserveVerb {
    /// Returns a value.
    Returns,
    /// Raises an error.
    Raises,
    /// Holds for every input.
    HoldsForAll,
    /// Exits with a status.
    Exits,
    /// Emits an output.
    Emits,
    /// Validates against a schema.
    Validates,
    /// Matches a pattern.
    MatchesPattern,
    /// Moves to a status.
    TransitionsTo,
    /// Renders a token.
    RendersToken,
    /// Triggers an action.
    TriggersAction,
    /// A file matches.
    FileMatches,
    /// A jury judges it.
    Judged,
}

/// Where a [`ResponseClause`]'s proof is observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProofLocus {
    /// A pytest run.
    Pytest,
    /// A property test run.
    Hypothesis,
    /// A command's exit status.
    CliExit,
    /// Captured log lines.
    LogCapture,
    /// A schema.
    Schema,
    /// Source text.
    Source,
    /// The state document.
    StateJson,
    /// A terminal UI snapshot.
    TuiSnapshot,
    /// A driven terminal UI session.
    TuiPilot,
    /// A golden file.
    Golden,
    /// A person.
    Human,
    /// A jury.
    Jury,
}

/// Whether one witness or every input proves a [`ResponseClause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Quantifier {
    /// One witness.
    #[default]
    Single,
    /// Every input.
    Forall,
}

/// The oracle tier of a criterion; a lower tier is cheaper and more
/// deterministic. The wire carries the tier number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u8", into = "u8")]
pub enum OracleTier {
    /// A static read of source text.
    T1Static = 1,
    /// A structural check.
    T2Structural = 2,
    /// A snapshot comparison.
    T3Snapshot = 3,
    /// A contract test.
    T4Contract = 4,
    /// A golden file comparison.
    T5Golden = 5,
    /// A person's approval.
    T6Approval = 6,
    /// A jury.
    T7Jury = 7,
}

/// A tier number outside the seven of [`OracleTier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not an oracle tier: expected 1 to 7")]
pub struct UnknownOracleTier(pub u8);

impl TryFrom<u8> for OracleTier {
    type Error = UnknownOracleTier;

    /// Maps a tier number to its tier.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownOracleTier`] for a number outside 1 to 7.
    fn try_from(tier: u8) -> Result<Self, Self::Error> {
        Ok(match tier {
            1 => Self::T1Static,
            2 => Self::T2Structural,
            3 => Self::T3Snapshot,
            4 => Self::T4Contract,
            5 => Self::T5Golden,
            6 => Self::T6Approval,
            7 => Self::T7Jury,
            other => return Err(UnknownOracleTier(other)),
        })
    }
}

impl From<OracleTier> for u8 {
    fn from(tier: OracleTier) -> Self {
        tier as Self
    }
}

/// Whether a criterion's subject was measured, assumed or accepted as a
/// risk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CriterionGrounding {
    /// Probed by a gate or a measured contract.
    Measured,
    /// Assumed from reading.
    #[default]
    Assumed,
    /// Shipped unverified under a Decision.
    AcceptedRisk,
}

/// A provenance edge from the planned Milestone to a promoted finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CampaignCitation {
    /// The promoted finding, as 0.7.4 spells its URN.
    pub finding_ref: String,
    /// What the plan took from it.
    pub note: String,
}

/// One unit of design intent and the criteria that claim to cover it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceAtom {
    /// The plan-local atom id.
    pub atom_id: String,
    /// The unit of design intent.
    pub text: String,
    /// The criteria, from any Task of the plan, that cover it.
    #[serde(default)]
    pub mapped_criterion_ids: Vec<String>,
}

/// A source atom the plan leaves unmapped on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DroppedAtom {
    /// The dropped atom's id.
    pub atom_ref: String,
    /// Why no criterion covers it.
    pub reason: String,
}

/// One new field, model, event, RPC or gate a plan introduces, and the
/// Task that builds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SurfaceProducerRef {
    /// The plan-local surface id.
    pub surface_id: String,
    /// What kind of surface it is.
    pub kind: NewSurfaceKind,
    /// The Task planned to build it; `None` when nobody is assigned.
    pub producer_ref: Option<TaskUrn>,
}

/// The kind of a [`SurfaceProducerRef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NewSurfaceKind {
    /// A record field.
    Field,
    /// A model.
    Model,
    /// An event.
    Event,
    /// A hub operation.
    Rpc,
    /// A gate.
    Gate,
}

/// A parent-revision Task a repair plan no longer creates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DroppedTask {
    /// The parent Task this revision no longer creates.
    pub task_ref: TaskUrn,
    /// Why the repair drops it.
    pub reason: String,
}

/// The URN of a Task, with the Task key it addresses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct TaskUrn {
    urn: Urn,
    key: TaskKey,
}

impl TaskUrn {
    /// Returns the Task key the URN addresses.
    #[must_use]
    pub const fn key(&self) -> &TaskKey {
        &self.key
    }
}

impl TryFrom<String> for TaskUrn {
    type Error = UrnError;

    /// Parses `value` as an entity URN of kind `task`.
    ///
    /// # Errors
    ///
    /// Returns the [`UrnError`] of [`Urn`] for a string that is not a URN,
    /// and [`UrnError::Malformed`] for a URN of another kind.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let urn: Urn = value.parse()?;
        // `Urn` exposes only its canonical spelling, whose last two path
        // segments of an entity URN are the kind and the key.
        let canonical = urn.to_string();
        let mut segments = canonical.rsplitn(3, '/');
        let (Some(key), Some("task")) = (segments.next(), segments.next()) else {
            return Err(UrnError::Malformed {
                urn: value,
                reason: "it addresses no Task",
            });
        };
        let key = key.parse()?;
        Ok(Self { urn, key })
    }
}

impl From<TaskUrn> for String {
    fn from(urn: TaskUrn) -> Self {
        urn.urn.to_string()
    }
}

/// Returns every plan-time refusal of `proposal`, in Task order and, inside
/// a Task, its kind first, then its criterion count, then its criteria in
/// order; an empty list means the proposal passes. No rule stops the
/// others.
///
/// The rules: a Task kind outside the closed set (`task_kind_unknown`); a
/// Task with more than [`MAX_CRITERIA_PER_TASK`] criteria (guard
/// [`COMPLEXITY_CEILING`], entity ref the Task key); a criterion that binds
/// no gate and is not attested (guard [`UNGATED_CRITERION`]); a criterion that
/// states a waiver reason (guard [`WAIVED_CRITERION`]); a gate id no
/// gate of the criterion's Task declares, one refusal per id (guard
/// [`UNRESOLVED_GATE`]); a criterion whose text or measurable signal names,
/// as a word, a Batch of the plan other than its Task's or a Task of the
/// plan in another Batch, one refusal per key (guard [`SCOPE_MISMATCH`]).
/// Every rule but the kind carries `schema_validation_failed`, and the
/// criterion rules the entity ref `<TASK>/<criterion id>`.
#[must_use]
pub fn check(proposal: &PlanRevisionProposal) -> Vec<DomainError> {
    let owners = scope_owners(&proposal.body);
    let mut refusals = Vec::new();
    for task in &proposal.body.tasks {
        let key = task.urn.key();
        // A planned Task is never imported, so it has no origin.
        if let Err(refusal) = DeclaredKind::resolve(key, task.kind.as_deref(), None) {
            refusals.push(refusal);
        }
        if task.criteria.len() > MAX_CRITERIA_PER_TASK {
            refusals.push(DomainError {
                code: ErrorCode::SchemaValidationFailed,
                message: format!(
                    "{key} carries {} criteria, over the ceiling of {MAX_CRITERIA_PER_TASK}",
                    task.criteria.len()
                ),
                entity_ref: Some(key.to_string()),
                guard: Some(COMPLEXITY_CEILING.to_owned()),
                remediation: format!(
                    "split {key} into Tasks of at most {MAX_CRITERIA_PER_TASK} criteria each"
                ),
            });
        }
        for criterion in &task.criteria {
            let entity_ref = format!("{key}/{}", criterion.id);
            refusals.extend(scope_refusals(task, criterion, &entity_ref, &owners));
            if criterion.waiver_reason.is_some() {
                refusals.push(DomainError {
                    code: ErrorCode::SchemaValidationFailed,
                    message: format!(
                        "{entity_ref}: the criterion states a waiver_reason, but a gate can't be waived"
                    ),
                    entity_ref: Some(entity_ref.clone()),
                    guard: Some(WAIVED_CRITERION.to_owned()),
                    remediation: "set waiver_reason to null, for a stored plan in a new revision that names it as parent_key; a criterion left unmet is answered by accepting with follow-ups"
                        .to_owned(),
                });
            }
            match criterion.gate_coverage(&task.gates) {
                GateCoverage::Resolved => {}
                GateCoverage::Ungated => {
                    // An attested criterion is proved by a principal, not a
                    // gate, so it binds none by design.
                    if criterion.evidence_kind != CriterionEvidenceKind::Attested {
                        refusals.push(DomainError {
                            code: ErrorCode::SchemaValidationFailed,
                            message: format!(
                                "{entity_ref}: a criterion that binds no gate is ungated, never satisfied"
                            ),
                            entity_ref: Some(entity_ref),
                            guard: Some(UNGATED_CRITERION.to_owned()),
                            remediation: format!(
                                "declare a gate on {key} and list its id in the criterion's gate_ids"
                            ),
                        });
                    }
                }
                GateCoverage::Unresolved(ids) => {
                    refusals.extend(ids.into_iter().map(|id| DomainError {
                        code: ErrorCode::SchemaValidationFailed,
                        message: format!(
                            "{entity_ref}: gate id {id} resolves to no gate {key} declares"
                        ),
                        entity_ref: Some(entity_ref.clone()),
                        guard: Some(UNRESOLVED_GATE.to_owned()),
                        remediation: format!(
                            "declare gate {id} in the gates of {key}, or remove it from gate_ids"
                        ),
                    }));
                }
            }
        }
    }
    refusals
}

/// Each Batch and Task key of `body` with the Batch that owns it: a Batch
/// owns itself and a Task belongs to its `batch_ref`.
fn scope_owners(body: &PlanBody) -> BTreeMap<String, &Urn> {
    let batches = body
        .batches
        .iter()
        .map(|batch| (last_segment(&batch.urn), &batch.urn));
    let tasks = body
        .tasks
        .iter()
        .map(|task| (task.urn.key().to_string(), &task.batch_ref));
    batches.chain(tasks).collect()
}

/// The key an entity URN addresses: the last segment of its canonical
/// spelling, the only form `Urn` exposes.
fn last_segment(urn: &Urn) -> String {
    let canonical = urn.to_string();
    canonical.rsplit('/').next().unwrap_or_default().to_owned()
}

/// The refusals of a criterion of `task` that names a scope its Batch does
/// not own: a key of `owners` owned by another Batch, found as a word of
/// the criterion's text or measurable signal, each key once.
fn scope_refusals(
    task: &PlannedTask,
    criterion: &CriterionSpec,
    entity_ref: &str,
    owners: &BTreeMap<String, &Urn>,
) -> Vec<DomainError> {
    let is_key_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut named: Vec<&str> = Vec::new();
    for word in [&criterion.text, &criterion.measurable_signal]
        .into_iter()
        .flat_map(|text| text.split(|c: char| !is_key_char(c)))
    {
        let foreign = owners
            .get(word)
            .is_some_and(|owner| **owner != task.batch_ref);
        if foreign && !named.contains(&word) {
            named.push(word);
        }
    }
    named
        .into_iter()
        .map(|scope| DomainError {
            code: ErrorCode::SchemaValidationFailed,
            message: format!(
                "{entity_ref}: the criterion names {scope}, which the Batch of {} does not own",
                task.urn.key()
            ),
            entity_ref: Some(entity_ref.to_owned()),
            guard: Some(SCOPE_MISMATCH.to_owned()),
            remediation: format!(
                "move the claim about {scope} to a criterion of a Task in the Batch that owns it"
            ),
        })
        .collect()
}

const fn yes() -> bool {
    true
}

// serde passes the field by reference.
const fn is_false(value: &bool) -> bool {
    !*value
}
