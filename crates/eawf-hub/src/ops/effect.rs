//! What an answer to a question starts. The hub itself runs the effect of
//! a sealed question, never the agent that asked for the approval.
//!
//! [`prepare`] checks the effect before the seal, so an answer whose effect
//! cannot take place seals nothing, and [`run`] makes it happen after. A
//! hub that stops between the two leaves an effect that is owed, which
//! [`at_boot`] runs, and `planning.plan_revision.apply` too.

use std::sync::Arc;

use eawf_model::domain::Receipt;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{Digest, PlanRevisionKey, ProjectCode};
use eawf_model::plan::PlanRevisionProposal;
use eawf_model::question::{
    DisplayBlock, OnSeal, OptionEffect, Question, QuestionKind, QuestionStatus, TreeNode,
};
use eawf_model::status::PlanRevisionStatus;
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, Notice, PlanApplied, QuestionSetOpened, RequestStamp};
use serde_json::Value;
use tokio::sync::MutexGuard;

use super::domain::{Stop, refusal, store_refusal};
use super::plan_apply::{self, Applying};
use super::{config, plan};
use crate::index::{Index, RunsLoaded};
use crate::notice::{self, Cause};
use crate::repo_state::RepoState;
use crate::server::Hub;

/// The actor of the records an effect writes.
const HUB_ACTOR: &str = "hub";

/// An effect [`prepare`] found possible, for [`run`] once its question is
/// sealed.
#[derive(Debug)]
pub(crate) enum Prepared {
    /// Nothing is left to do.
    Done,
    /// The setting named first is set to the value beside it: a login is
    /// written before the seal, so an answer sent again finishes one that
    /// stopped between the two.
    LoginSet(String, String),
    /// The plan can be applied with this record.
    Apply(Box<PlanApplied>),
}

/// Whether the hub can run `effect`; a question with any other never opens.
pub(crate) const fn is_built(effect: &OnSeal) -> bool {
    match effect {
        OnSeal::ApplyPlan { .. }
        | OnSeal::SetLogin { .. }
        | OnSeal::RecordDecision { .. }
        | OnSeal::None {} => true,
        OnSeal::ShipOpen { .. }
        | OnSeal::Accept { .. }
        | OnSeal::Release { .. }
        | OnSeal::AmendEnvelope { .. }
        | OnSeal::Delete { .. }
        | OnSeal::ContinueJob { .. }
        | OnSeal::GrantWeb { .. } => false,
    }
}

/// Checks that the effect of `question` can take place, under the mutation
/// guard `alone` of its repository `state`. `question` holds its answer and
/// is not sealed in the log yet; hold the guard until [`run`] is done.
///
/// # Errors
///
/// Stops with the refusals of [`plan_apply::record`] and of [`as_shown`]
/// for a plan that cannot be applied, with that of [`bound`] for a plan the
/// question did not show, as a login that cannot be written does, and with
/// an internal error for an effect that is not built.
pub(crate) async fn prepare(
    hub: &Hub,
    state: &Arc<RepoState>,
    alone: &MutexGuard<'_, ()>,
    question: &Question,
) -> Result<Prepared, Stop> {
    match (&question.on_seal, question.outcome()) {
        (OnSeal::ApplyPlan { plan }, Some(OptionEffect::Reject)) => {
            state.read(|index| bound(index, question, plan))?;
            Ok(Prepared::Done)
        }
        (OnSeal::None {} | OnSeal::RecordDecision { .. }, _)
        | (_, None | Some(OptionEffect::Reject | OptionEffect::Revise))
        | (OnSeal::ApplyPlan { .. }, Some(OptionEffect::Choose)) => Ok(Prepared::Done),
        (OnSeal::ApplyPlan { plan }, Some(OptionEffect::Approve)) => {
            let runs = state
                .load_runs_locked(alone)
                .await
                .map_err(|error| store_refusal(state, &error))?;
            state.read(|index| as_shown(index, state.project(), question, plan, runs))?;
            hub.workers.loops.follow(state);
            Ok(match plan_apply::record(hub, state, alone, plan).await? {
                Applying::Applied(_) => Prepared::Done,
                Applying::Write(applied) => Prepared::Apply(applied),
            })
        }
        (OnSeal::SetLogin { provider, value }, _) => {
            let setting = format!("accounts.{provider}.auth");
            let file = hub.workers.user_config.clone();
            let (key, login) = (setting.clone(), value.clone());
            blocking(move || config::set_user(&file, &key, &login)).await?;
            Ok(Prepared::LoginSet(setting, value.clone()))
        }
        (effect, _) => Err(Stop::Internal(format!(
            "{} opened with an effect that is not built: {effect:?}",
            question.key
        ))),
    }
}

/// Makes the effect `prepared` happen in the repository `state`, whose
/// mutation guard `alone` was held since [`prepare`].
///
/// # Errors
///
/// Stops with the store's refusal when a record is not written: the
/// question is sealed then and its effect is owed.
pub(crate) async fn run(
    state: &RepoState,
    alone: &MutexGuard<'_, ()>,
    prepared: Prepared,
) -> Result<(), Stop> {
    let Prepared::Apply(applied) = prepared else {
        return Ok(());
    };
    let plan = applied.plan.clone();
    write_applied(state, alone, applied)
        .await
        .map(drop)
        .map_err(|stop| match stop {
            Stop::Refused(errors) => Stop::Refused(
                errors
                    .into_iter()
                    .map(|error| DomainError {
                        message: format!(
                            "the approval of {plan} is sealed, but the plan is not applied: {}",
                            error.message
                        ),
                        remediation: format!("run eawf plan apply {plan}"),
                        ..error
                    })
                    .collect(),
            ),
            Stop::Internal(message) => Stop::Internal(message),
        })
}

/// Applies the plan `key` on the operator's sealed approval, unless it is
/// applied already, under the mutation guard `alone` of `state`. Returns
/// the receipt of the apply and whether it was there before. A notice about
/// a plan that is not owed any more leaves the inbox on the way.
///
/// # Errors
///
/// Stops with `protected_approval_required` when no sealed answer approves
/// the plan, and as [`plan_apply::record`], [`as_shown`] and the store do;
/// nothing is written then.
pub(crate) async fn apply_plan(
    hub: &Hub,
    state: &Arc<RepoState>,
    alone: &MutexGuard<'_, ()>,
    key: &PlanRevisionKey,
) -> Result<(Receipt, bool), Stop> {
    let runs = state
        .load_runs_locked(alone)
        .await
        .map_err(|error| store_refusal(state, &error))?;
    clear_settled(state, runs).await;
    state.read(|index| approved(index, state.project(), key, runs))?;
    hub.workers.loops.follow(state);
    match plan_apply::record(hub, state, alone, key).await? {
        Applying::Applied(receipt) => Ok((receipt, true)),
        Applying::Write(applied) => write_applied(state, alone, applied)
            .await
            .map(|receipt| (receipt, false)),
    }
}

/// Runs what the last hub of the repository `state` left undone: it opens
/// the plan question of each VALIDATED plan that has none, and applies each
/// plan whose approval is sealed. A plan that cannot be applied any more
/// leaves one notice that names the cause, written again only when the cause
/// changed, and so does a plan whose question cannot open. The notice of a
/// plan that is applied, superseded or asked about by now clears. A failure
/// is logged and left for the next start.
pub(crate) async fn at_boot(hub: &Hub, state: &Arc<RepoState>) {
    for key in state.read(unasked) {
        let Err(stop) = plan::ask(state, &key).await else {
            continue;
        };
        tracing::warn!(plan = key.as_str(), ?stop, "the plan question did not open");
        let next = state.read(|index| {
            let plan = index.plan(key.as_str());
            plan.map_or(key.clone(), |(plan, _)| {
                plan::next_parent(index, plan).clone()
            })
        });
        let text = format!(
            "{key} is submitted, but its plan question cannot open: {}; correct that and send the same submit again, or submit a new plan that names {next} as its parent",
            reason(stop)
        );
        file(state, Cause::PlanNotAsked, &key, text).await;
    }
    for key in state.read(owed) {
        // The plan applied before it may have superseded this one.
        if !state.read(owed).contains(&key) {
            continue;
        }
        let alone = state.mutating().await;
        let Err(stop) = apply_plan(hub, state, &alone, &key).await else {
            tracing::info!(plan = key.as_str(), "the approved plan is applied");
            continue;
        };
        tracing::warn!(
            plan = key.as_str(),
            ?stop,
            "the approved plan was not applied"
        );
        let text = format!(
            "{key} is approved but not applied: {}; correct that and run eawf plan apply {key}, or submit a new plan in its place",
            reason(stop)
        );
        file(state, Cause::EffectNotRun, &key, text).await;
    }
    match state.load_runs().await {
        Ok(runs) => clear_settled(state, runs).await,
        Err(error) => tracing::warn!(%error, "the notices of plans were not looked at"),
    }
}

/// Files the notice of `cause` about the plan `key` with `text`, unless the
/// inbox of `state` shows it already. A failure is logged.
async fn file(state: &RepoState, cause: Cause, key: &PlanRevisionKey, text: String) {
    let filed = async {
        let about = subject(state, key)?;
        let refused = |error| Stop::from(store_refusal(state, &error));
        let runs = state.load_runs().await.map_err(refused)?;
        let notice = notice::key(cause, Some(&about));
        let stands = state.read(|index| {
            let filed = index.notices(runs).get(&notice);
            filed.is_some_and(|notice| notice.text == text)
        });
        if !stands {
            notice::file(state, cause, Some(about), text)
                .await
                .map_err(refused)?;
        }
        Ok::<(), Stop>(())
    };
    if let Err(stop) = filed.await {
        tracing::error!(
            plan = key.as_str(),
            ?stop,
            "the notice of the plan was not filed"
        );
    }
}

/// Finishes the plans of the set `opened` whose approval is sealed and
/// whose apply did not happen, as when the answer that approved them is
/// sent again.
///
/// # Errors
///
/// As [`apply_plan`].
pub(crate) async fn finish(
    hub: &Hub,
    state: &Arc<RepoState>,
    alone: &MutexGuard<'_, ()>,
    opened: &QuestionSetOpened,
) -> Result<(), Stop> {
    let owed = state.read(|index| -> Vec<PlanRevisionKey> {
        let keys = owed(index).into_iter();
        keys.filter(|key| asked(index, key).is_some_and(|(set, _)| set.set.key == opened.set.key))
            .collect()
    });
    for key in owed {
        apply_plan(hub, state, alone, &key).await?;
    }
    Ok(())
}

/// The plan question of the PlanRevision `key`, with the set that holds it.
/// A question about another content under the same key, as a client of an
/// earlier release could open, is not it.
pub(crate) fn asked<'i>(
    index: &'i Index,
    key: &PlanRevisionKey,
) -> Option<(&'i QuestionSetOpened, &'i Question)> {
    let (proposal, _) = index.plan(key.as_str())?;
    let content = digest(proposal).ok()?;
    index.question_sets().values().find_map(|opened| {
        let mut questions = opened.questions.iter();
        questions
            .find(|question| {
                plan_of(question) == Some(key) && question.bound_digest.as_ref() == Some(&content)
            })
            .map(|question| (opened, question))
    })
}

/// The digest an approval of `proposal` is bound to, over its canonical
/// JSON.
///
/// # Errors
///
/// Stops with an internal error when the digest does not form.
pub(crate) fn digest(proposal: &PlanRevisionProposal) -> Result<Digest, Stop> {
    serde_json::to_value(proposal)
        .map_err(|error| Stop::Internal(error.to_string()))
        .and_then(|value| digest_of(&value))
}

/// The digest over the canonical JSON of `value`.
///
/// # Errors
///
/// Stops with an internal error when the digest does not form.
pub(crate) fn digest_of(value: &Value) -> Result<Digest, Stop> {
    RequestStamp::new("", "", value)
        .map(|stamp| stamp.digest)
        .map_err(|error| Stop::Internal(error.to_string()))
}

/// Runs `work`, which reads or writes files, off the async threads.
///
/// # Errors
///
/// Stops as `work` does, and with an internal error when it panicked.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Stop> + Send + 'static,
) -> Result<T, Stop> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Stop::Internal(error.to_string()))?
}

/// The plan `question` asks to approve; `None` for any other question.
fn plan_of(question: &Question) -> Option<&PlanRevisionKey> {
    if let OnSeal::ApplyPlan { plan } = &question.on_seal
        && question.kind == QuestionKind::Approval
    {
        return Some(plan);
    }
    None
}

/// Whether the operator's sealed answer to `question` approves.
fn approves(question: &Question) -> bool {
    question.status == QuestionStatus::Sealed && question.outcome() == Some(OptionEffect::Approve)
}

/// The VALIDATED plans without a plan question.
fn unasked(index: &Index) -> Vec<PlanRevisionKey> {
    index
        .plans()
        .filter(|(plan, status)| {
            *status == PlanRevisionStatus::Validated && asked(index, &plan.key).is_none()
        })
        .map(|(plan, _)| plan.key.clone())
        .collect()
}

/// The plans whose approval is sealed and that are not applied.
fn owed(index: &Index) -> Vec<PlanRevisionKey> {
    index
        .plans()
        .filter(|(plan, status)| {
            *status == PlanRevisionStatus::Validated
                && asked(index, &plan.key).is_some_and(|(_, question)| approves(question))
        })
        .map(|(plan, _)| plan.key.clone())
        .collect()
}

/// Accepts the plan `key` when the operator approved it as it was
/// submitted and applying it still does what they approved, or when its
/// status says already whether it can be applied.
///
/// # Errors
///
/// Stops with `protected_approval_required` when no sealed answer approves
/// the plan, and as [`as_shown`] does.
pub(crate) fn approved(
    index: &Index,
    project: &ProjectCode,
    key: &PlanRevisionKey,
    runs: RunsLoaded,
) -> Result<(), Stop> {
    let settled = index
        .plan(key.as_str())
        .is_some_and(|(_, status)| status != PlanRevisionStatus::Validated);
    if settled {
        return Ok(());
    }
    match asked(index, key) {
        Some((_, question)) if approves(question) => as_shown(index, project, question, key, runs),
        _ => Err(plan::unapproved(index, key).into()),
    }
}

/// Accepts the plan `key` when it is the one `question` showed.
///
/// # Errors
///
/// Refuses with `transition_guard_failed` when its digest is not the one
/// the question is bound to.
fn bound(index: &Index, question: &Question, key: &PlanRevisionKey) -> Result<(), Stop> {
    let now = index
        .plan(key.as_str())
        .map(|(proposal, _)| digest(proposal))
        .transpose()?;
    if now.is_none() || now == question.bound_digest {
        // An unknown plan is refused where it is applied.
        return Ok(());
    }
    Err(refusal(
        ErrorCode::TransitionGuardFailed,
        key.as_str(),
        format!("{key} is not the plan that {} showed", question.key),
        "submit the plan again under a free key",
    )
    .into())
}

/// Accepts the plan `key` when applying it now does what `question` showed.
/// The proposal cannot change, but the state it is applied to can: a DRAFT
/// or a Milestone of a planned key may be there only since. What
/// [`compared`] leaves out may differ.
///
/// # Errors
///
/// Stops as [`bound`] does and with the findings of a plan that cannot be
/// applied, and refuses with `transition_guard_failed`, naming the first
/// difference, when the effect is another one.
fn as_shown(
    index: &Index,
    project: &ProjectCode,
    question: &Question,
    key: &PlanRevisionKey,
    runs: RunsLoaded,
) -> Result<(), Stop> {
    bound(index, question, key)?;
    let Some((proposal, PlanRevisionStatus::Validated)) = index.plan(key.as_str()) else {
        // Where it is applied, the status says whether it can be.
        return Ok(());
    };
    let (_, now) = plan::question_of(index, project, proposal, runs)?;
    let (shown, now) = (compared(&question.display), compared(&now.display));
    if shown == now {
        return Ok(());
    }
    let next = plan::next_parent(index, proposal);
    Err(refusal(
        ErrorCode::TransitionGuardFailed,
        key.as_str(),
        format!(
            "applying {key} would now do something else than {} shows: {}",
            question.key,
            difference(&shown, &now)
        ),
        &format!(
            "submit a new PlanRevision that names {next} as its parent: its question shows the effect as it is now"
        ),
    )
    .into())
}

/// The lines of the trees of a plan question, its `display`, that tell what
/// the approval does. The first one, the Milestone, is there without its
/// title: a child plan keeps the title the Milestone has, which may be
/// edited meanwhile, and the title a first plan sets is in the proposal,
/// which cannot change.
fn compared(display: &[DisplayBlock]) -> Vec<TreeNode> {
    let trees = display.iter().filter_map(|block| {
        if let DisplayBlock::Tree { nodes, .. } = block {
            Some(nodes.clone())
        } else {
            None
        }
    });
    let mut lines: Vec<TreeNode> = trees.flatten().collect();
    if let Some(milestone) = lines.first_mut()
        && let Some((key, _)) = milestone.label.split_once(' ')
    {
        milestone.label = key.to_owned();
    }
    lines
}

/// The first line of `now` that `shown` lacks, beside what was shown in its
/// place, or else the first one that is gone.
fn difference(shown: &[TreeNode], now: &[TreeNode]) -> String {
    let spelled = |line: &TreeNode| match &line.note {
        Some(note) => format!("{} ({note})", line.label),
        None => line.label.clone(),
    };
    let key = |line: &TreeNode| line.label.split(' ').next().map(str::to_owned);
    if let Some(added) = now.iter().find(|line| !shown.contains(line)) {
        let before = shown
            .iter()
            .find(|line| line.depth == added.depth && key(line) == key(added));
        return match before {
            Some(before) => format!("it showed {}, now {}", spelled(before), spelled(added)),
            None => format!("now also {}", spelled(added)),
        };
    }
    match shown.iter().find(|line| !now.contains(line)) {
        Some(gone) => format!("no longer {}", spelled(gone)),
        None => "its lines are in another order".to_owned(),
    }
}

/// Clears each notice of `state` about an approved plan that is not owed any
/// more, as it was applied or superseded, and about a plan without a
/// question that has one now or was superseded. A notice that stays is
/// logged.
pub(crate) async fn clear_settled(state: &RepoState, runs: RunsLoaded) {
    let settled: Vec<Notice> = state.read(|index| {
        let current = [
            (Cause::EffectNotRun, owed(index)),
            (Cause::PlanNotAsked, unasked(index)),
        ];
        let standing: Vec<String> = current
            .iter()
            .flat_map(|(cause, plans)| plans.iter().map(move |plan| (*cause, plan)))
            .filter_map(|(cause, plan)| Some(notice::key(cause, Some(&subject(state, plan).ok()?))))
            .collect();
        let filed = index.notices(runs).values();
        filed
            .filter(|notice| {
                current
                    .iter()
                    .any(|(cause, _)| cause.as_str() == notice.code)
                    && !standing.contains(&notice.key)
            })
            .cloned()
            .collect()
    });
    for notice in settled {
        let key = notice.key.clone();
        let cleared = Notice {
            text: "the plan needs nothing any more".to_owned(),
            cleared: true,
            ..notice
        };
        if let Err(error) = write(state, Body::Notice(cleared)).await {
            tracing::error!(notice = key, %error, "the notice of the plan was not cleared");
        }
    }
}

/// Writes `applied` and returns its receipt.
async fn write_applied(
    state: &RepoState,
    alone: &MutexGuard<'_, ()>,
    applied: Box<PlanApplied>,
) -> Result<Receipt, Stop> {
    let refused = |error| Stop::from(store_refusal(state, &error));
    let runs = state.load_runs_locked(alone).await.map_err(refused)?;
    let plan = applied.plan.clone();
    let filed_under = applied.request.as_ref().map(|r| r.idempotency_key.clone());
    write(state, Body::PlanApplied(applied))
        .await
        .map_err(refused)?;
    clear_settled(state, runs).await;
    filed_under
        .and_then(|key| {
            state.read(|index| {
                index
                    .answered(&key, runs)
                    .map(|(_, receipt)| receipt.clone())
            })
        })
        .ok_or_else(|| Stop::Internal(format!("the apply of {plan} left no receipt")))
}

/// Writes `body` as the hub and waits for its acknowledgement.
async fn write(state: &RepoState, body: Body) -> Result<(), eawf_store::error::StoreError> {
    let actor = HUB_ACTOR.to_owned();
    state.submit(NewRecord { actor, body })?.await.map(drop)
}

/// The URN of the PlanRevision `key` of the repository `state`.
fn subject(state: &RepoState, key: &PlanRevisionKey) -> Result<Urn, Stop> {
    let project = state.project();
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::PlanRevision(key.clone()),
    })
    .map_err(|error| Stop::Internal(error.to_string()))
}

/// The text of `stop` for the operator.
pub(crate) fn reason(stop: Stop) -> String {
    match stop {
        Stop::Refused(errors) => {
            let messages: Vec<String> = errors.into_iter().map(|error| error.message).collect();
            messages.join("; ")
        }
        Stop::Internal(message) => message,
    }
}
