//! `eawf plan`: submit, approve, apply, show and list PlanRevisions.

use std::io::{self, Write};

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::entity_read::{EntityDetail, EntityGroup, EntityShowParams};
use eawf_model::keys::{PlanRevisionKey, QuestionSetKey};
use eawf_model::plan::{
    AcceptanceStep, ApplyPlanParams, ApprovePlanParams, CriterionSpec, DroppedTask,
    MilestoneCreateSpec, OwnerPrincipal, PlanBody, PlanRevisionProposal, PlannedBatch, PlannedGate,
    PlannedTask, SubmitPlanParams,
};
use eawf_model::question::QuestionStatus;
use eawf_model::question_read::OpenedSet;
use eawf_model::urn::Urn;
use serde::Serialize;
use serde_json::Value;

use super::question::{filled, text_lines, wrapped};
use super::{Invocation, question};
use crate::hub_call::{self, Hub, Retry, plain};
use crate::payload::{self, Payload, PayloadArgs};
use crate::usage::Failure;

/// The verbs of `eawf plan`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Submit a PlanRevision proposal read from a payload file.
    Submit(Submit),
    /// Print the operator's answer that approved a PlanRevision.
    Approve(Approve),
    /// Print the applied Milestone, and apply an approved PlanRevision that is not applied yet.
    Apply(Apply),
    /// Print one PlanRevision.
    Show(Show),
    /// List the PlanRevisions.
    List,
}

/// Arguments of `eawf plan submit`.
#[derive(Debug, Args)]
pub struct Submit {
    /// The flags of a payload verb.
    #[command(flatten)]
    pub payload: PayloadArgs,

    /// The idempotency key to send instead of the payload's own.
    #[arg(long, value_name = "key")]
    pub idempotency_key: Option<String>,
}

/// Arguments of `eawf plan approve`.
#[derive(Debug, Args)]
pub struct Approve {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf plan apply`.
#[derive(Debug, Args)]
pub struct Apply {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf plan show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The PlanRevision's key.
    #[arg(value_name = "PRV")]
    pub plan: String,
}

/// Runs `eawf plan` and its verbs: `plan submit --example` prints the
/// example request, and `plan submit --check` validates the payload file
/// and has the hub run every plan rule on it with `dry_run`, writing
/// nothing.
///
/// # Errors
///
/// Returns the usage error of a missing payload file or a malformed key,
/// the refusals of a payload file that fails its schema (exit 2), the
/// failures of the hub call, and the defect of an example that does not
/// build.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let group = EntityGroup::Plan;
    match command {
        Command::Submit(args) if args.payload.example => {
            payload::print_example(Payload::SubmitPlanParams)
        }
        Command::Submit(args) => submit(&args, invocation),
        Command::Approve(args) => approve(args, invocation),
        Command::Apply(args) => apply(args, invocation),
        Command::Show(args) => show(args, invocation),
        Command::List => hub_call::list(invocation, group),
    }
}

/// Sends the payload file as `planning.plan_revision.submit`, from the
/// repository the command runs in, and prints the question the operator
/// answers; `--check` sends it as a dry run.
fn submit(args: &Submit, invocation: &Invocation) -> Result<(), Failure> {
    let path = payload::from_spec(invocation, &args.payload)?;
    let mut request: SubmitPlanParams = payload::read(Payload::SubmitPlanParams, path)
        .map_err(|errors| hub_call::refuse(invocation, errors))?;
    let repo = hub_call::repository(invocation)?;
    request.cwd = repo.main_root;
    request.dry_run = args.payload.check;
    if let Some(key) = &args.idempotency_key {
        request.idempotency_key.clone_from(key);
    }
    let mut hub = Hub::connect(invocation)?;
    let answer = hub.ask("planning.plan_revision.submit", &request)?;
    let result = hub_call::mutation_result(&answer);
    let set = result.as_ref().and_then(|result| result.question.as_ref());
    hub_call::print_answer(invocation, &answer, |out| {
        if request.dry_run {
            return hub_call::receipt_text(&answer, out);
        }
        let plan = &request.proposal.key;
        let replayed = if result.as_ref().is_some_and(|result| result.replayed) {
            " (replayed)"
        } else {
            ""
        };
        writeln!(out, "{plan} is submitted{replayed}")?;
        if let Some(set) = set {
            let opened = question::opened(&mut hub, &request.cwd, set.as_str());
            asked_text(plan, set, opened.as_ref(), out)?;
            if let Some(question) = opened.as_ref().and_then(|opened| opened.questions.first()) {
                question::replaced_text(&mut hub, &request.cwd, question, out)?;
            }
        }
        hub_call::notes_text(&answer, out)
    })
}

/// Renders the plan question of the submitted plan `plan`, the set `set`, read as
/// `opened`: what became of it, or the commands that read and approve it.
fn asked_text(
    plan: &PlanRevisionKey,
    set: &QuestionSetKey,
    opened: Option<&OpenedSet>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let asked = opened.and_then(|opened| opened.questions.first());
    let key = asked.map_or(set.as_str(), |question| question.key.as_str());
    if let Some(question) = asked.filter(|question| question.status != QuestionStatus::Waiting) {
        return writeln!(
            out,
            "its question {key} of {set} {}",
            question::settled(question)
        );
    }
    writeln!(out, "its question {key} of {set} waits for the operator")?;
    writeln!(out, "read the plan:")?;
    writeln!(out, "    eawf question show {key}")?;
    writeln!(out, "read every intent, criterion and gate command:")?;
    writeln!(out, "    eawf plan show {plan}")?;
    writeln!(out, "approve it, in your own terminal:")?;
    writeln!(out, "    eawf question reply {key} --pick approve")
}

/// Prints the operator's answer that approved the plan, and the command
/// that applies it when it is not applied.
fn approve(args: Approve, invocation: &Invocation) -> Result<(), Failure> {
    let key: PlanRevisionKey = hub_call::key(&args.plan, EntityGroup::Plan)?;
    let repo = hub_call::repository(invocation)?;
    let request = ApprovePlanParams {
        cwd: repo.main_root,
        key,
        expected_revision: hub_call::NOT_READ,
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    let mut hub = Hub::connect(invocation)?;
    let answer = hub.ask("planning.plan_revision.approve", &request)?;
    let set = hub_call::mutation_result(&answer).and_then(|result| result.question);
    hub_call::print_answer(invocation, &answer, |out| {
        writeln!(out, "{} is approved", request.key)?;
        let opened = set.and_then(|set| question::opened(&mut hub, &request.cwd, set.as_str()));
        if let Some(question) = opened.as_ref().and_then(|opened| opened.questions.first()) {
            writeln!(out, "{} {}", question.key, question::settled(question))?;
        }
        hub_call::notes_text(&answer, out)
    })
}

/// Prints the Milestone of an approved plan, which the hub applies first
/// when that did not happen yet.
fn apply(args: Apply, invocation: &Invocation) -> Result<(), Failure> {
    let key: PlanRevisionKey = hub_call::key(&args.plan, EntityGroup::Plan)?;
    let repo = hub_call::repository(invocation)?;
    let request = ApplyPlanParams {
        cwd: repo.main_root,
        key,
        expected_revision: hub_call::NOT_READ,
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    let mut hub = Hub::connect(invocation)?;
    let answer = hub.ask("planning.plan_revision.apply", &request)?;
    let result = hub_call::mutation_result(&answer);
    hub_call::print_answer(invocation, &answer, |out| {
        let already = if result.as_ref().is_some_and(|result| result.replayed) {
            " already"
        } else {
            ""
        };
        writeln!(out, "{} is applied{already}", request.key)?;
        let set = result.and_then(|result| result.question);
        let opened = set.and_then(|set| question::opened(&mut hub, &request.cwd, set.as_str()));
        if let Some(question) = opened.as_ref().and_then(|opened| opened.questions.first()) {
            question::milestone_text(&mut hub, &request.cwd, question, out)?;
        }
        hub_call::notes_text(&answer, out)
    })
}

/// Prints one PlanRevision: a submitted one in full, an imported one as its
/// record.
fn show(args: Show, invocation: &Invocation) -> Result<(), Failure> {
    let repo = hub_call::repository(invocation)?;
    let params = EntityShowParams {
        cwd: repo.main_root,
        group: EntityGroup::Plan,
        key: args.plan,
    };
    Hub::connect(invocation)?.finish("entity.show", &params, |answer, out| {
        if let Answer::EntityShow(shown) = answer
            && let EntityDetail::Plan(detail) = &shown.record.detail
            && let Some(proposal) = &detail.proposal
        {
            let status = shown.record.status.as_deref().unwrap_or("-");
            return plan_text(proposal, status, out);
        }
        hub_call::record_text(answer, out)
    })
}

/// Renders everything `proposal` says, as an approval accepts all of it. A
/// line that goes on or quotes a text starts with a bar, so no text of the
/// plan reads as a line of its own. The patterns below name every field, so
/// a new one is not left out unseen.
fn plan_text(proposal: &PlanRevisionProposal, status: &str, out: &mut dyn Write) -> io::Result<()> {
    let PlanRevisionProposal {
        key,
        author,
        body,
        parent_key,
    } = proposal;
    let PlanBody {
        milestone_urn: _,
        milestone,
        batches,
        tasks,
        citations,
        source_atoms,
        dropped_atoms,
        new_surfaces,
        dropped_tasks,
    } = body;
    writeln!(out, "{key}  {status}")?;
    let OwnerPrincipal {
        principal_kind,
        principal_id,
    } = author;
    let author = format!("{} {principal_id}", word(principal_kind));
    field(out, "", "author", &author)?;
    if let Some(parent) = parent_key {
        writeln!(out, "repairs: {parent}")?;
    }
    writeln!(out)?;
    milestone_spec_text(milestone, out)?;
    let mut placed = 0;
    for batch in batches {
        let PlannedBatch {
            urn,
            repository_ref,
            title,
        } = batch;
        let key = tail(urn);
        writeln!(out)?;
        let head = format!("Batch {key}  ");
        wrapped(out, &head, "  | ", title.as_deref().unwrap_or_default())?;
        field(out, "  ", "repository", repository_ref)?;
        for task in tasks.iter().filter(|task| tail(&task.batch_ref) == key) {
            placed += 1;
            task_text(task, out)?;
        }
    }
    if placed < tasks.len() {
        writeln!(out, "\nTasks in no Batch of the plan")?;
        let lost = |task: &&PlannedTask| {
            let batch = tail(&task.batch_ref);
            !batches.iter().any(|each| tail(&each.urn) == batch)
        };
        for task in tasks.iter().filter(lost) {
            task_text(task, out)?;
        }
    }
    if !dropped_tasks.is_empty() {
        writeln!(out, "\nDropped Tasks")?;
        for DroppedTask { task_ref, reason } in dropped_tasks {
            field(out, "  ", task_ref.key().as_str(), reason)?;
        }
    }
    values_text("Citations", citations, out)?;
    values_text("Source atoms", source_atoms, out)?;
    values_text("Dropped atoms", dropped_atoms, out)?;
    values_text("New surfaces", new_surfaces, out)
}

/// Renders the Milestone a plan creates.
fn milestone_spec_text(milestone: &MilestoneCreateSpec, out: &mut dyn Write) -> io::Result<()> {
    let MilestoneCreateSpec {
        key,
        primary_track_ref,
        contributing_track_refs,
        title,
        description,
        outcome,
        appetite,
        target_date,
        exclusions,
        acceptance_journey,
        required_batch_refs,
    } = milestone;
    wrapped(out, &format!("Milestone {key}  "), "  | ", title)?;
    field(out, "  ", "Track", &tail(primary_track_ref))?;
    keys(out, "  ", "with Tracks", contributing_track_refs)?;
    if let Some(description) = description {
        prose(out, "  ", "description", description)?;
    }
    prose(out, "  ", "outcome", outcome)?;
    field(out, "  ", "appetite", &word(appetite))?;
    if let Some(date) = target_date {
        field(out, "  ", "target date", date)?;
    }
    for exclusion in exclusions {
        field(out, "  ", "leaves out", exclusion)?;
    }
    for step in acceptance_journey {
        let AcceptanceStep {
            step_id,
            actor,
            action,
            expected_observation,
            evidence_kinds,
            required,
        } = step;
        let name = format!("acceptance step {}{}", plain(step_id), optional(*required));
        field(out, "  ", &name, &format!("{}: {action}", word(actor)))?;
        field(out, "    ", "expected", expected_observation)?;
        field(out, "    ", "evidence", &word(evidence_kinds))?;
    }
    keys(out, "  ", "needs Batches", required_batch_refs)
}

/// Renders the planned Task `task` with its criteria and gate commands.
fn task_text(task: &PlannedTask, out: &mut dyn Write) -> io::Result<()> {
    let PlannedTask {
        urn,
        batch_ref: _,
        priority,
        intent,
        criteria,
        depends_on,
        write_claims,
        run_purpose,
        exclusive,
        title,
        description,
        role,
        effort,
        kind,
        gates,
    } = task;
    writeln!(out)?;
    let head = format!("  Task {}  ", urn.key());
    wrapped(out, &head, INNER_REST, title.as_deref().unwrap_or_default())?;
    let mut facts = vec![format!("priority {}", word(priority))];
    facts.extend(
        effort
            .as_ref()
            .map(|effort| format!("effort {}", word(effort))),
    );
    facts.extend(role.as_ref().map(|role| format!("role {}", word(role))));
    facts.extend(
        run_purpose
            .as_ref()
            .map(|run| format!("runs to {}", word(run))),
    );
    facts.extend(kind.as_ref().map(|kind| format!("kind {kind}")));
    if *exclusive {
        facts.push("runs alone in its Milestone".to_owned());
    }
    wrapped(out, INNER, INNER_REST, &facts.join("; "))?;
    prose(out, INNER, "intent", intent)?;
    if let Some(description) = description {
        prose(out, INNER, "description", description)?;
    }
    let needed: Vec<&str> = depends_on.iter().map(|urn| urn.key().as_str()).collect();
    if needed.is_empty() {
        writeln!(out, "{INNER}needs no Task")?;
    } else {
        field(out, INNER, "needs", &needed.join(", "))?;
    }
    if write_claims.is_empty() {
        writeln!(out, "{INNER}claims no path")?;
    } else {
        let claims = write_claims.iter().map(|path| exact(path));
        filled(out, &format!("{INNER}claims: "), INNER_REST, claims)?;
    }
    for criterion in criteria {
        criterion_text(criterion, out)?;
    }
    for PlannedGate { id, argv } in gates {
        let head = format!("{INNER}gate {}: ", plain(id));
        filled(out, &head, INNER_REST, argv.iter().map(|arg| exact(arg)))?;
    }
    Ok(())
}

/// Renders the criterion `criterion` of a planned Task.
fn criterion_text(criterion: &CriterionSpec, out: &mut dyn Write) -> io::Result<()> {
    let CriterionSpec {
        id,
        text,
        kind,
        acceptance_style,
        evidence_kind,
        gate_ids,
        required,
        waiver_reason,
        quality_dimension,
        measurable_signal,
        response,
        oracle_tier,
        grounding,
        contract_refs,
        accepted_risk_decision_ref,
    } = criterion;
    let name = format!("criterion {}{}", plain(id), optional(*required));
    field(out, INNER, &name, text)?;
    let deeper = "      ";
    let proof = if gate_ids.is_empty() {
        "no gate".to_owned()
    } else {
        format!("gates {}", gate_ids.join(", "))
    };
    let facts = [
        proof,
        word(evidence_kind),
        word(acceptance_style),
        kind.clone(),
        word(quality_dimension),
        word(grounding),
    ];
    field(out, deeper, "proved by", &facts.join("; "))?;
    field(out, deeper, "signal", measurable_signal)?;
    if let Some(reason) = waiver_reason {
        field(out, deeper, "gate waived", reason)?;
    }
    if let Some(response) = response {
        field(out, deeper, "response", &word(response))?;
    }
    if let Some(tier) = oracle_tier {
        field(out, deeper, "oracle tier", &word(tier))?;
    }
    if !contract_refs.is_empty() {
        field(out, deeper, "contracts", &contract_refs.join(", "))?;
    }
    if let Some(decision) = accepted_risk_decision_ref {
        field(out, deeper, "risk accepted in", decision)?;
    }
    Ok(())
}

/// The indent of the lines of a Task.
const INNER: &str = "    ";

/// The start of the lines that go on one of a Task.
const INNER_REST: &str = "      | ";

/// Writes `name` and `text` after `indent`, wrapped.
fn field(out: &mut dyn Write, indent: &str, name: &str, text: &str) -> io::Result<()> {
    let rest = format!("{indent}  | ");
    wrapped(out, &format!("{indent}{name}: "), &rest, text)
}

/// Writes `name` and `text` like [`field`], but a text of several lines
/// below `name`, line by line, so that its paragraphs and lists stay apart.
fn prose(out: &mut dyn Write, indent: &str, name: &str, text: &str) -> io::Result<()> {
    let text = text.trim();
    if text.lines().count() < 2 {
        return field(out, indent, name, text);
    }
    writeln!(out, "{indent}{name}:")?;
    text_lines(out, &format!("{indent}  "), text)
}

/// Writes the keys of `urns` as the field `name`; nothing for none.
fn keys(out: &mut dyn Write, indent: &str, name: &str, urns: &[Urn]) -> io::Result<()> {
    if urns.is_empty() {
        return Ok(());
    }
    let keys: Vec<String> = urns.iter().map(tail).collect();
    field(out, indent, name, &keys.join(", "))
}

/// Writes `values` under `title`, each as JSON; nothing for none.
fn values_text<T: Serialize>(title: &str, values: &[T], out: &mut dyn Write) -> io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    writeln!(out, "\n{title}")?;
    values
        .iter()
        .try_for_each(|value| wrapped(out, "  - ", "    | ", &word(value)))
}

/// The key `urn` ends in; a URN exposes only its canonical spelling.
fn tail(urn: &Urn) -> String {
    let urn = urn.to_string();
    urn.rsplit('/').next().unwrap_or_default().to_owned()
}

/// `value` as its wire form: a name as it is, a list of names joined by
/// commas, anything else as JSON.
fn word(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value: Value| hub_call::field_text(&value))
        .unwrap_or_default()
}

/// The mark of what need not pass.
const fn optional(required: bool) -> &'static str {
    if required { "" } else { " (optional)" }
}

/// `text`, a path or an argument of a command, exactly as it is: in quotes
/// and with escapes unless every character of it is a plain one.
fn exact(text: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || "_-./:=@%+,*".contains(c);
    if !text.is_empty() && text.chars().all(bare) {
        text.to_owned()
    } else {
        format!("{text:?}")
    }
}

#[cfg(test)]
mod tests {
    use eawf_model::plan::PlanRevisionProposal;

    use super::{exact, plan_text};

    #[test]
    fn plan_answer_shows_every_field_of_a_repair_plan() -> Result<(), Box<dyn std::error::Error>> {
        let proposal: PlanRevisionProposal =
            serde_json::from_str(include_str!("../../tests/fixtures/plan-every-field.json"))?;
        let shown = include_str!("../../tests/fixtures/plan-every-field.txt");
        let mut out = Vec::new();
        plan_text(&proposal, "VALIDATED", &mut out)?;
        assert_eq!(String::from_utf8(out)?, shown);
        Ok(())
    }

    #[test]
    fn exact_quotes_what_a_reader_could_take_for_something_else() {
        for bare in ["just", "-p", "src/parser/", "a=b", "--x=1,2"] {
            assert_eq!(exact(bare), bare);
        }
        assert_eq!(exact(""), "\"\"");
        assert_eq!(exact("a  b"), "\"a  b\"");
        assert_eq!(exact("a;b\n\u{1b}"), "\"a;b\\n\\u{1b}\"");
        assert_eq!(exact("\u{202e}x\u{200b}"), "\"\\u{202e}x\\u{200b}\"");
    }
}
