//! What applying a PlanRevision changes: [`check`] says why a proposal
//! cannot be applied to the state of its repository, and [`record`] builds
//! the one `plan.applied` record that applies it.
//!
//! A first plan makes its Milestone ACTIVE and files its Batches and Tasks
//! PLANNED. A child of the APPLIED plan of an ACTIVE Milestone only
//! appends Batches with new Tasks and drops PLANNED Tasks. Any other plan
//! is a first plan, a child that repairs a plan never applied included.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use eawf_git::repo::branch_commit;
use eawf_git::{CALL_LIMIT, GitError, closed};
use eawf_layout::Repo;
use eawf_model::domain::Receipt;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{
    BatchKey, CriterionKey, MilestoneKey, PlanRevisionKey, ProjectCode, TaskKey, TrackKey,
};
use eawf_model::kind::DeclaredKind;
use eawf_model::plan::{self, PlanRevisionProposal, PlannedBatch, PlannedTask};
use eawf_model::rows::{
    BatchRow, GateArgv, MilestoneRow, ObjectId, RepoPath, StoredMilestoneStatus, TaskCriterion,
    TaskGate, TaskRow,
};
use eawf_model::run::RunBinding;
use eawf_model::status::{
    BatchStatus, EntityRef, EntityStatus, Lifecycle, MilestoneStatus, PlanRevisionStatus,
    TaskStatus, TrackStatus,
};
use eawf_model::urn::{Urn, UrnTarget};
use eawf_store::log::STATE_BODY_CAP;
use eawf_store::record::{Body, EntityRow, PlanApplied, RequestStamp};
use serde_json::json;
use tokio::sync::MutexGuard;

use super::dispatch::{effective, run_status};
use super::domain::{Stop, not_found, refusal, store_refusal, subject_of};
use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded, is_terminal};
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::server::Hub;

/// The operation every `plan.applied` record is stamped with.
const APPLY: &str = "planning.plan_revision.apply";

/// The setting naming the branch pull requests land on.
const INTEGRATION_BRANCH: &str = "vcs.integration_branch";

/// The integration branch of a repository whose settings name none.
const DEFAULT_INTEGRATION_BRANCH: &str = "main";

/// The folder of the branches among the references.
const HEADS: &str = "refs/heads/";

/// The folder of the remotes' branches among the references.
const REMOTES: &str = "refs/remotes/";

/// The remote pull requests go to, known also where none is set up.
const ORIGIN: &str = "origin";

/// git's own folder in a checkout.
const GIT_DIR: &str = ".git";

/// What [`record`] found the apply of a PlanRevision to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applying {
    /// The plan is APPLIED; this is the receipt of the record that applied
    /// it, and there is nothing to write.
    Applied(Receipt),
    /// The body to write to apply the plan.
    Write(Box<PlanApplied>),
}

/// Returns every reason `proposal` cannot be applied to the repository of
/// `index`, whose code is `project`, the plan rules of [`plan::check`]
/// first; empty when it can. A URN of another project ends the pass, as
/// the keys of such a plan are not those of this repository.
/// Each names its key in `entity_ref`, and carries
/// `schema_validation_failed` for a malformed value and
/// `transition_guard_failed` for a state that forbids the plan. `runs`
/// proves the index holds its run stream, as every status read asks.
///
/// What the main checkout has checked out is judged by [`record`] alone, as
/// it can change until then.
#[must_use]
pub fn check(
    index: &Index,
    project: &ProjectCode,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Vec<DomainError> {
    judge(index, project, proposal, runs)
        .err()
        .unwrap_or_default()
}

/// Builds the record that applies the submitted PlanRevision `key` in the
/// repository `state`, and writes nothing. `alone` is the repository's
/// mutation guard; hold it until the record is acknowledged, so the state
/// the plan was checked against is the one it changes.
///
/// A first plan takes the branch the main checkout has checked out and its
/// commit as the Milestone's `branch` and `base`; a child keeps both. The
/// record is stamped with a key derived from the plan, whoever asked, so a
/// later apply finds its receipt.
///
/// # Errors
///
/// Returns [`Stop::Refused`] with `identity_not_found` for a plan that was
/// not submitted here, `illegal_transition` for one that is superseded,
/// rejected or a draft, every finding of [`check`], and
/// `transition_guard_failed` when a first plan meets a main checkout with
/// no branch, a branch without a commit or the integration branch; and the
/// refusal of a settings file that does not load. Returns
/// [`Stop::Internal`] when git or a file cannot be read.
pub async fn record(
    hub: &Hub,
    state: &Arc<RepoState>,
    alone: &MutexGuard<'_, ()>,
    key: &PlanRevisionKey,
) -> Result<Applying, Stop> {
    let runs = state
        .load_runs_locked(alone)
        .await
        .map_err(|error| store_refusal(state, &error))?;
    let reader = Arc::clone(state);
    let user_config = hub.workers.user_config.clone();
    let key = key.clone();
    tokio::task::spawn_blocking(move || prepare(&reader, &user_config, &key, runs))
        .await
        .map_err(|error| Stop::Internal(error.to_string()))?
}

/// Accepts `body`, a record about the PlanRevision `key`, when the log keeps
/// it inline. The index does not read a body moved to a blob, so a larger
/// one would be lost to every reader.
///
/// # Errors
///
/// Returns the refusal of a body over [`STATE_BODY_CAP`].
pub(crate) fn oversize(key: &PlanRevisionKey, body: &Body) -> Result<(), DomainError> {
    let kind = body.kind();
    let bytes = serde_json::to_vec(body)
        .map_err(|error| malformed(key.as_str(), format!("{key} does not encode: {error}"), ""))?
        .len();
    if bytes <= STATE_BODY_CAP {
        return Ok(());
    }
    Err(forbidden(
        key.as_str(),
        format!(
            "the {} record of {key} takes {bytes} bytes, over the {STATE_BODY_CAP} one record may",
            kind.as_str()
        ),
        "split the work: submit a first plan with some of the Batches, and once it is applied a child revision of it with the rest",
    ))
}

/// The steps of [`record`] that wait on files and git.
fn prepare(
    state: &RepoState,
    user_config: &Path,
    key: &PlanRevisionKey,
    runs: RunsLoaded,
) -> Result<Applying, Stop> {
    let mut applied = match state.read(|index| decide(index, state.project(), key, runs))? {
        Applying::Applied(receipt) => return Ok(Applying::Applied(receipt)),
        Applying::Write(applied) => applied,
    };
    if applied.supersedes.is_none() {
        let (branch, base) = checked_out(state.repo(), user_config, key)?;
        applied.milestone.branch = Some(branch);
        applied.milestone.base = Some(base);
    }
    // The branch and its commit were not there to be counted before.
    let body = Body::PlanApplied(applied.clone());
    oversize(key, &body).map_err(|error| Stop::Refused(vec![error]))?;
    Ok(Applying::Write(applied))
}

/// The idempotency key the apply of `plan` is filed under.
fn receipt_key(plan: &PlanRevisionKey) -> String {
    format!("plan.apply:{plan}")
}

/// Decides on `index`, that of the repository `project`, what applying the
/// PlanRevision `key` is, with the branch and the base of a first plan
/// still unset.
fn decide(
    index: &Index,
    project: &ProjectCode,
    key: &PlanRevisionKey,
    runs: RunsLoaded,
) -> Result<Applying, Stop> {
    let (proposal, status) = index
        .plan(key.as_str())
        .ok_or_else(|| not_found(key.as_str()))?;
    match status {
        PlanRevisionStatus::Validated | PlanRevisionStatus::Approved => {
            judge(index, project, proposal, runs)
                .map(|applied| Applying::Write(Box::new(applied)))
                .map_err(Stop::Refused)
        }
        PlanRevisionStatus::Applied => index
            .answered(&receipt_key(key), runs)
            .map(|(_, receipt)| Applying::Applied(receipt.clone()))
            .ok_or_else(|| Stop::Internal(format!("{key} is APPLIED and no receipt says so"))),
        PlanRevisionStatus::Draft
        | PlanRevisionStatus::Rejected
        | PlanRevisionStatus::Superseded => Err(refusal(
            ErrorCode::IllegalTransition,
            key.as_str(),
            format!("{key} is {}, so it cannot be applied", status.as_str()),
            "submit a new PlanRevision",
        )
        .into()),
    }
}

/// Reads the branch the main checkout of `repo` has checked out and its
/// commit, for the Milestone of `plan`. `user_config` is the user's
/// settings file.
fn checked_out(
    repo: &Repo,
    user_config: &Path,
    plan: &PlanRevisionKey,
) -> Result<(String, ObjectId), Refusal> {
    let main = &repo.main_root;
    let unread = |error: String| {
        Refusal::Internal(format!(
            "cannot read what the main checkout has checked out: {error}"
        ))
    };
    let git = |error: GitError| unread(error.to_string());
    let refuse = |problem: String| {
        Refusal::Domain(forbidden(
            plan.as_str(),
            format!("{plan} needs a feature branch to land on: {problem}"),
            "switch the main checkout to a feature branch with a commit, then run the same command again",
        ))
    };
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--symbolic-full-name",
        "HEAD",
    ];
    let output = closed(main, &args, CALL_LIMIT).map_err(git)?;
    let no_commit = || refuse("the main checkout's branch has no commit yet".to_owned());
    let head = match output.status.code() {
        Some(0) => String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        // How a quiet rev-parse answers for a name without a commit.
        Some(1) => return Err(no_commit()),
        _ => return Err(unread(String::from_utf8_lossy(&output.stderr).into_owned())),
    };
    let Some(branch) = head.strip_prefix(HEADS) else {
        return Err(refuse(
            "the main checkout has no branch checked out".to_owned(),
        ));
    };
    let settings = effective(user_config, repo)?;
    let integration = settings
        .settings
        .get(INTEGRATION_BRANCH)
        .and_then(|resolved| resolved.value.as_ref()?.as_str())
        .unwrap_or(DEFAULT_INTEGRATION_BRANCH);
    let args = [
        "config",
        "--null",
        "--name-only",
        "--get-regexp",
        r"^remote\.",
    ];
    let output = closed(main, &args, CALL_LIMIT).map_err(git)?;
    // git config answers 1 when no key matches.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(unread(String::from_utf8_lossy(&output.stderr).into_owned()));
    }
    let keys = String::from_utf8_lossy(&output.stdout);
    // A key is `remote.<name>.<variable>`, and the name may hold dots.
    let remotes = keys
        .split('\0')
        .filter_map(|key| Some(key.strip_prefix("remote.")?.rsplit_once('.')?.0));
    let tracked = integration.strip_prefix(REMOTES).unwrap_or(integration);
    let of_remote = |remote: &str| {
        tracked
            .strip_prefix(remote)
            .and_then(|rest| rest.strip_prefix('/'))
            == Some(branch)
    };
    if branch == integration
        || integration.strip_prefix(HEADS) == Some(branch)
        || remotes.chain([ORIGIN]).any(of_remote)
    {
        return Err(refuse(format!(
            "the main checkout is on {branch}, the integration branch"
        )));
    }
    let commit = branch_commit(main, &head, CALL_LIMIT)
        .map_err(git)?
        .ok_or_else(no_commit)?;
    let base = ObjectId::try_from(commit).map_err(|error| unread(error.to_string()))?;
    Ok((branch.to_owned(), base))
}

/// Finds each URN of `proposal` that addresses nothing of the repository
/// `project`, once per URN.
fn foreign(project: &ProjectCode, proposal: &PlanRevisionProposal) -> Vec<DomainError> {
    let body = &proposal.body;
    let spec = &body.milestone;
    let tasks = body
        .tasks
        .iter()
        .flat_map(|task| [&task.urn].into_iter().chain(&task.depends_on))
        .chain(body.dropped_tasks.iter().map(|dropped| &dropped.task_ref))
        .chain(
            body.new_surfaces
                .iter()
                .filter_map(|surface| surface.producer_ref.as_ref()),
        );
    let entities = [&body.milestone_urn, &spec.primary_track_ref]
        .into_iter()
        .chain(&spec.contributing_track_refs)
        .chain(&spec.required_batch_refs)
        .chain(body.batches.iter().map(|batch| &batch.urn))
        .chain(body.tasks.iter().map(|task| &task.batch_ref))
        .map(Urn::to_string)
        .chain(tasks.map(|urn| String::from(urn.clone())))
        .filter(|urn| {
            urn.parse()
                .ok()
                .and_then(|urn: Urn| subject_of(project, &urn))
                .is_none()
        });
    let repositories = body
        .batches
        .iter()
        .map(|batch| batch.repository_ref.clone())
        .filter(|urn| !names_repository(project, urn));
    let mut seen = BTreeSet::new();
    entities
        .chain(repositories)
        .filter(|urn| seen.insert(urn.clone()))
        .map(|urn| {
            malformed(
                &urn,
                format!("{urn} addresses nothing of the repository {project}"),
                "send only URNs of the repository the plan is submitted to",
            )
        })
        .collect()
}

/// Whether `reference` names the repository `project`: as its [`Urn`], or
/// in the 0.7.4 forms that end in `/repository/<code>`, which [`Urn`] does
/// not read.
fn names_repository(project: &ProjectCode, reference: &str) -> bool {
    Urn::new(UrnTarget::Repository(project.clone())).is_ok_and(|urn| {
        let short = urn.to_string();
        [
            format!("{short}/repository/{project}"),
            format!("{short}/{project}/{project}/repository/{project}"),
            short,
        ]
        .iter()
        .any(|form| form == reference)
    })
}

/// Judges `proposal` on `index`, that of the repository `project`, and
/// returns the change it makes, with no branch or base for a first plan, or
/// every finding.
pub(crate) fn judge(
    index: &Index,
    project: &ProjectCode,
    proposal: &PlanRevisionProposal,
    runs: RunsLoaded,
) -> Result<PlanApplied, Vec<DomainError>> {
    let mut findings = plan::check(proposal);
    let foreign = foreign(project, proposal);
    if !foreign.is_empty() {
        findings.extend(foreign);
        return Err(findings);
    }
    let mut judge = Judge {
        index,
        runs,
        proposal,
        findings,
    };
    judge.milestone_urn();
    judge.tracks();
    let parent = proposal
        .parent_key
        .as_ref()
        .filter(|parent| status_of_plan(index, parent) == Some(PlanRevisionStatus::Applied));
    let milestone = match parent {
        Some(parent) => judge.kept_milestone(parent),
        None if judge.imported_parent() => None,
        None => judge.activated_milestone(),
    };
    let batches = judge.batches();
    judge.required(&batches);
    let order: BTreeMap<BatchKey, usize> = batches
        .iter()
        .enumerate()
        .map(|(position, batch)| (batch.key.clone(), position))
        .collect();
    let tasks = judge.tasks(&order);
    judge.dependencies(&order);
    judge.promoted();
    judge.cycles();
    // The dropped Tasks of a plan that repairs one never applied were never
    // filed, so there is nothing to cancel.
    let cancelled = if parent.is_some() {
        judge.dropped()
    } else {
        Vec::new()
    };
    let mut findings = judge.findings;
    let key = &proposal.key;
    let request = RequestStamp::new(APPLY, &receipt_key(key), &json!({ "key": key }))
        .map_err(|error| findings.push(malformed(key.as_str(), error.to_string(), "")))
        .ok();
    if let Some(milestone) = milestone
        && findings.is_empty()
    {
        let applied = PlanApplied {
            plan: key.clone(),
            supersedes: parent.cloned(),
            milestone,
            batches,
            tasks,
            cancelled,
            request,
        };
        match oversize(key, &Body::PlanApplied(Box::new(applied.clone()))) {
            Ok(()) => return Ok(applied),
            Err(finding) => findings.push(finding),
        }
    }
    Err(findings)
}

/// One judgement of a proposal: what it reads, and the findings so far.
/// Each step pushes what it finds and goes on, so one pass finds all.
struct Judge<'a> {
    index: &'a Index,
    runs: RunsLoaded,
    proposal: &'a PlanRevisionProposal,
    findings: Vec<DomainError>,
}

impl<'a> Judge<'a> {
    fn status(&self, entity: &EntityRef) -> Option<CurrentStatus> {
        self.index.status(entity, self.runs)
    }

    fn exists(&self, kind: EntityKind, key: &str) -> bool {
        self.index.revision(kind, key, self.runs).is_some()
    }

    /// Finds a Milestone URN of another key than the Milestone's.
    fn milestone_urn(&mut self) {
        let body = &self.proposal.body;
        let key = &body.milestone.key;
        if key_of::<MilestoneKey>(&body.milestone_urn).as_ref() != Some(key) {
            self.findings.push(malformed(
                key.as_str(),
                format!("milestone_urn does not address {key}, the key of the Milestone"),
                "send the URN of the Milestone's key",
            ));
        }
    }

    /// Finds each Track of the Milestone that is unknown or RETIRED.
    fn tracks(&mut self) {
        let spec = &self.proposal.body.milestone;
        for urn in [&spec.primary_track_ref]
            .into_iter()
            .chain(&spec.contributing_track_refs)
        {
            let Some(track) = self.addressed::<TrackKey>(urn, "Track") else {
                continue;
            };
            let status = self.status(&EntityRef::Track(track.clone()));
            let problem = if !self.exists(EntityKind::Track, track.as_str()) {
                "does not exist in this repository"
            } else if status
                == Some(CurrentStatus::Known(EntityStatus::Track(
                    TrackStatus::Retired,
                )))
            {
                "is RETIRED"
            } else {
                continue;
            };
            self.findings.push(forbidden(
                track.as_str(),
                format!("the Track {track} {problem}"),
                "name an ACTIVE Track, or create one with eawf track create",
            ));
        }
    }

    /// The key `urn` addresses, read as `K`; a finding when it addresses
    /// something other than a `what`.
    fn addressed<K: FromStr>(&mut self, urn: &Urn, what: &str) -> Option<K> {
        let key = key_of(urn);
        if key.is_none() {
            let spelled = urn.to_string();
            self.findings.push(malformed(
                &spelled,
                format!("{spelled} addresses no {what}"),
                "correct the URN",
            ));
        }
        key
    }

    /// Finds a parent that is an imported APPLIED plan, and returns whether
    /// it is one: the order of an imported plan's Batches and Tasks is not
    /// indexed, so no child can extend or drop them.
    fn imported_parent(&mut self) -> bool {
        let Some(parent) = &self.proposal.parent_key else {
            return false;
        };
        let applied = self
            .index
            .entity("plan_revision", parent.as_str())
            .is_some_and(|row| row["converted"]["status"] == PlanRevisionStatus::Applied.as_str());
        if applied {
            self.findings.push(forbidden(
                parent.as_str(),
                format!("{parent} is an applied plan imported from eawf 0.7.4, which no child can change"),
                "plan the new work as a new Milestone, with no parent",
            ));
        }
        applied
    }

    /// The Milestone row of a first plan: a new Milestone, or a PLANNED one
    /// that no plan was applied to. Finds a first plan without a Batch,
    /// whose Milestone could never be finished.
    fn activated_milestone(&mut self) -> Option<MilestoneRow> {
        let plan = &self.proposal.key;
        if self.proposal.body.batches.is_empty() {
            self.findings.push(malformed(
                plan.as_str(),
                format!("{plan} is a first plan without a Batch"),
                "add a Batch with a Task",
            ));
        }
        let spec = &self.proposal.body.milestone;
        let key = &spec.key;
        let status = self.status(&EntityRef::Milestone(key.clone()));
        let problem = match status {
            None if !self.exists(EntityKind::Milestone, key.as_str()) => None,
            None => Some("has no status".to_owned()),
            Some(CurrentStatus::Known(EntityStatus::Milestone(MilestoneStatus::Planned))) => {
                (self.index.milestone_plan(key.as_str()) == Some(PlanRevisionStatus::Applied))
                    .then(|| "has an applied plan already".to_owned())
            }
            Some(status) => Some(format!("is {}", spelled(&status))),
        };
        if let Some(problem) = problem {
            self.findings.push(forbidden(
                key.as_str(),
                format!("{key} {problem}, and a first plan needs a new or PLANNED Milestone"),
                "use a free Milestone key, or name the applied plan of an ACTIVE Milestone as parent_key",
            ));
        }
        let track = key_of(&spec.primary_track_ref)?;
        let status = StoredMilestoneStatus::try_from(MilestoneStatus::Active)
            .map_err(|error| {
                self.findings
                    .push(malformed(key.as_str(), error.to_string(), ""));
            })
            .ok()?;
        Some(MilestoneRow {
            key: key.clone(),
            track,
            title: spec.title.clone(),
            description: spec.description.clone().unwrap_or_default(),
            status,
            branch: None,
            base: None,
        })
    }

    /// The Milestone row a child of the applied plan `parent` leaves as it
    /// is. Finds a child that changes nothing.
    fn kept_milestone(&mut self, parent: &PlanRevisionKey) -> Option<MilestoneRow> {
        let plan = &self.proposal.key;
        let body = &self.proposal.body;
        if body.batches.is_empty() && body.tasks.is_empty() && body.dropped_tasks.is_empty() {
            self.findings.push(malformed(
                plan.as_str(),
                format!("{plan} adds no Batch to {parent} and drops no Task of it"),
                "add a Batch with a Task, or name the Tasks to drop in dropped_tasks",
            ));
        }
        let key = &self.proposal.body.milestone.key;
        let of_parent = self
            .index
            .plan(parent.as_str())
            .is_some_and(|(plan, _)| plan.body.milestone.key == *key);
        let active = self.status(&EntityRef::Milestone(key.clone()))
            == Some(CurrentStatus::Known(EntityStatus::Milestone(
                MilestoneStatus::Active,
            )));
        match self.index.row(EntityKind::Milestone, key.as_str()) {
            Some(EntityRow::Milestone(row)) if of_parent && active => Some(row.clone()),
            _ => {
                self.findings.push(forbidden(
                    key.as_str(),
                    format!(
                        "{} is a child of the applied plan {parent}, and {key} is not the ACTIVE Milestone of that plan",
                        self.proposal.key
                    ),
                    "name the Milestone of the parent plan while it is ACTIVE, or no parent",
                ));
                None
            }
        }
    }

    /// The rows of the plan's Batches in plan order. Finds each Batch
    /// without a Task, which could never be finished.
    fn batches(&mut self) -> Vec<BatchRow> {
        let proposal = self.proposal;
        let filled: BTreeSet<BatchKey> = proposal
            .body
            .tasks
            .iter()
            .filter_map(|task| key_of(&task.batch_ref))
            .collect();
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for PlannedBatch { urn, title, .. } in &proposal.body.batches {
            let Some(key) = self.addressed::<BatchKey>(urn, "Batch") else {
                continue;
            };
            if !self.adoptable(&key) || !seen.insert(key.clone()) {
                self.findings.push(taken(key.as_str()));
            }
            if !filled.contains(&key) {
                self.findings.push(malformed(
                    key.as_str(),
                    format!("{key} has no Task"),
                    "add a Task to the Batch, or leave the Batch out",
                ));
            }
            rows.push(BatchRow {
                key,
                milestone: proposal.body.milestone.key.clone(),
                status: BatchStatus::Planned,
                title: title.clone(),
            });
        }
        rows
    }

    /// Whether a plan may file the Batch `key`: no record names it, or it is
    /// a PLANNED Batch of the plan's Milestone that never held a Task.
    fn adoptable(&self, key: &BatchKey) -> bool {
        let planned = CurrentStatus::Known(EntityStatus::Batch(BatchStatus::Planned));
        !self.exists(EntityKind::Batch, key.as_str())
            || (self.status(&EntityRef::Batch(key.clone())) == Some(planned)
                && self.index.batch_milestone(key.as_str())
                    == Some(&self.proposal.body.milestone.key)
                && self.index.batch_tasks(key.as_str()).is_empty())
    }

    /// Finds each Batch the Milestone requires that is neither one of
    /// `batches`, those of the plan, nor one it has already.
    fn required(&mut self, batches: &[BatchRow]) {
        let spec = &self.proposal.body.milestone;
        for urn in &spec.required_batch_refs {
            let Some(key) = self.addressed::<BatchKey>(urn, "Batch") else {
                continue;
            };
            let mut known = batches
                .iter()
                .chain(self.index.batches_there(spec.key.as_str()));
            if !known.any(|row| row.key == key) {
                self.findings.push(forbidden(
                    key.as_str(),
                    format!(
                        "{} requires {key}, which is no Batch of this plan or of the Milestone",
                        spec.key
                    ),
                    "add the Batch to the plan, or take it out of required_batch_refs",
                ));
            }
        }
    }

    /// The rows of the plan's Tasks by priority, then by plan position.
    /// `order` holds the plan's Batches.
    fn tasks(&mut self, order: &BTreeMap<BatchKey, usize>) -> Vec<TaskRow> {
        let mut planned: Vec<&PlannedTask> = self.proposal.body.tasks.iter().collect();
        planned.sort_by_key(|task| task.priority as u8);
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for task in planned {
            let key = task.urn.key();
            if !self.unclaimed(key) || !seen.insert(key) {
                self.findings.push(taken(key.as_str()));
            }
            self.unended_runs(key);
            let batch = self.addressed::<BatchKey>(&task.batch_ref, "Batch");
            if let Some(batch) = batch.as_ref().filter(|batch| !order.contains_key(batch)) {
                self.findings.push(forbidden(
                    key.as_str(),
                    format!("{key} belongs to {batch}, which is no Batch of this plan"),
                    "add the Batch to the plan, or name one the plan adds",
                ));
            }
            rows.extend(self.task_row(task, batch));
        }
        rows
    }

    /// Finds each Run bound to the Task `key` that has not ended, a reviewer
    /// Run included. One of a promoted DRAFT started without the claims and
    /// gates of the plan, and one of a dropped Task would work for nothing.
    fn unended_runs(&mut self, key: &TaskKey) {
        if !self.exists(EntityKind::Task, key.as_str()) {
            return;
        }
        let binding = RunBinding::Task(key.clone());
        for row in self.index.created_rows() {
            let EntityRow::Run(row) = row else { continue };
            if row.binding != binding {
                continue;
            }
            let run = &row.key;
            if let Some(status) = run_status(self.index, run, self.runs)
                && !is_terminal(status)
            {
                self.findings.push(forbidden(
                    key.as_str(),
                    format!("{key} has the Run {run}, and {run} is {}", status.as_str()),
                    "wait until the Run ends, or cancel it, then try again",
                ));
            }
        }
    }

    /// Whether a plan may file the Task `key`: no record names it, or it is
    /// a DRAFT no plan put in a Batch. One demoted out of an applied plan
    /// is still listed in the Batch of that plan.
    fn unclaimed(&self, key: &TaskKey) -> bool {
        match self.status(&EntityRef::Task(key.clone())) {
            None => !self.exists(EntityKind::Task, key.as_str()),
            Some(status) => {
                let bound = matches!(
                    self.index.row(EntityKind::Task, key.as_str()),
                    Some(EntityRow::Task(row)) if row.batch.is_some()
                );
                status == CurrentStatus::Known(EntityStatus::Task(TaskStatus::Draft)) && !bound
            }
        }
    }

    /// The PLANNED row of `task` in `batch`; `None` with a finding for each
    /// value that fails its form.
    fn task_row(&mut self, task: &PlannedTask, batch: Option<BatchKey>) -> Option<TaskRow> {
        let key = task.urn.key();
        let before = self.findings.len();
        // Audit verdicts and gate results name a criterion or gate by its
        // id alone.
        let ids = task.criteria.iter().map(|criterion| criterion.id.as_str());
        for id in repeated(ids) {
            self.findings.push(malformed(
                &format!("{key}/{id}"),
                format!("{key} has more than one criterion {id}"),
                "give each criterion of the Task its own id",
            ));
        }
        for id in repeated(task.gates.iter().map(|gate| gate.id.as_str())) {
            self.findings.push(malformed(
                &format!("{key}/{id}"),
                format!("{key} has more than one gate {id}"),
                "give each gate of the Task its own id",
            ));
        }
        let mut criteria = Vec::new();
        for criterion in &task.criteria {
            match criterion.id.parse::<CriterionKey>() {
                Ok(id) => criteria.push(TaskCriterion {
                    id,
                    text: criterion.text.clone(),
                    gate_ids: criterion.gate_ids.clone(),
                }),
                Err(error) => self.findings.push(malformed(
                    &format!("{key}/{}", criterion.id),
                    format!("{key}: {error}"),
                    "number the criteria of the Task c1, c2 and so on",
                )),
            }
        }
        let mut gates = Vec::new();
        for gate in &task.gates {
            match GateArgv::try_from(gate.argv.clone()) {
                Ok(argv) => gates.push(TaskGate {
                    id: gate.id.clone(),
                    argv,
                }),
                Err(error) => self.findings.push(malformed(
                    &format!("{key}/{}", gate.id),
                    format!("{key}: gate {}: {error}", gate.id),
                    "give the gate its command line",
                )),
            }
        }
        let mut write_claims = Vec::new();
        for claim in &task.write_claims {
            match claimed(key, claim) {
                Ok(path) => write_claims.push(path),
                Err(finding) => self.findings.push(finding),
            }
        }
        // The plan rules name an unknown kind, so it gets no second finding.
        let kind = DeclaredKind::resolve(key, task.kind.as_deref(), None).ok()?;
        if self.findings.len() > before {
            return None;
        }
        Some(TaskRow {
            key: key.clone(),
            title: task.title.clone().unwrap_or_else(|| key.to_string()),
            kind,
            intent: task.intent.clone(),
            criteria,
            write_claims,
            effort_bucket: task.effort,
            batch,
            depends_on: task
                .depends_on
                .iter()
                .map(|needed| needed.key().clone())
                .collect(),
            gates,
            exclusive: task.exclusive,
            status: TaskStatus::Planned,
        })
    }

    /// The Tasks created or applied through the hub that are neither
    /// CANCELLED nor DROPPED.
    fn live_tasks(&self) -> impl Iterator<Item = &'a TaskRow> {
        self.index
            .created_rows()
            .filter_map(|row| match row {
                EntityRow::Task(row) => Some(&**row),
                EntityRow::Track(_)
                | EntityRow::Milestone(_)
                | EntityRow::Batch(_)
                | EntityRow::Run(_) => None,
            })
            .filter(|row| {
                !matches!(
                    self.status(&EntityRef::Task(row.key.clone())),
                    Some(CurrentStatus::Known(EntityStatus::Task(
                        TaskStatus::Cancelled | TaskStatus::Dropped
                    )))
                )
            })
    }

    /// Finds each DRAFT Task the plan promotes that a Task of a Batch the
    /// Milestone has already depends on. The Batches of the plan come after
    /// those, so the dependency would wait for a later Batch.
    fn promoted(&mut self) {
        let body = &self.proposal.body;
        let planned: BTreeSet<&TaskKey> = body.tasks.iter().map(|task| task.urn.key()).collect();
        let dropped: BTreeSet<&TaskKey> = body
            .dropped_tasks
            .iter()
            .map(|dropped| dropped.task_ref.key())
            .collect();
        let mut found = Vec::new();
        for row in self.live_tasks() {
            let Some(batch) = row.batch.as_ref().filter(|batch| {
                self.index.batch_milestone(batch.as_str()) == Some(&body.milestone.key)
            }) else {
                continue;
            };
            if planned.contains(&row.key) || dropped.contains(&row.key) {
                continue;
            }
            for needed in row.depends_on.iter().filter(|key| planned.contains(key)) {
                found.push(forbidden(
                    needed.as_str(),
                    format!(
                        "{} of the earlier Batch {batch} depends on {needed}, which the plan puts in a later Batch",
                        row.key
                    ),
                    "leave the Task out of the plan, or drop the dependent Task too",
                ));
            }
        }
        self.findings.extend(found);
    }

    /// Finds each dependency on a Task of a later Batch of `order`, on an
    /// unknown Task, and on one that will never be COMPLETED.
    fn dependencies(&mut self, order: &BTreeMap<BatchKey, usize>) {
        let tasks = &self.proposal.body.tasks;
        let position = |task: &PlannedTask| {
            let batch: BatchKey = key_of(&task.batch_ref)?;
            order.get(&batch).copied()
        };
        let planned: BTreeMap<&TaskKey, Option<usize>> = tasks
            .iter()
            .map(|task| (task.urn.key(), position(task)))
            .collect();
        for task in tasks {
            let key = task.urn.key();
            for needed in task.depends_on.iter().map(|urn| urn.key()) {
                let problem = match planned.get(needed) {
                    Some(batch) => match (batch, position(task)) {
                        (Some(theirs), Some(own)) if *theirs > own => {
                            "which is in a later Batch".to_owned()
                        }
                        _ => continue,
                    },
                    None => match self.status(&EntityRef::Task(needed.clone())) {
                        Some(CurrentStatus::Known(EntityStatus::Task(
                            status @ (TaskStatus::Cancelled | TaskStatus::Dropped),
                        ))) => format!("which is {}", status.as_str()),
                        None if !self.exists(EntityKind::Task, needed.as_str()) => {
                            "which does not exist".to_owned()
                        }
                        _ => continue,
                    },
                };
                self.findings.push(forbidden(
                    key.as_str(),
                    format!("{key} depends on {needed}, {problem}"),
                    "depend on a Task of the same or an earlier Batch",
                ));
            }
        }
    }

    /// The Tasks `key` depends on: as the plan says for a Task of the plan,
    /// as its row says for any other.
    fn needs(&self, key: &TaskKey) -> Vec<TaskKey> {
        let planned = self
            .proposal
            .body
            .tasks
            .iter()
            .find(|task| task.urn.key() == key);
        match (planned, self.index.row(EntityKind::Task, key.as_str())) {
            (Some(task), _) => task
                .depends_on
                .iter()
                .map(|urn| urn.key().clone())
                .collect(),
            (None, Some(EntityRow::Task(row))) => row.depends_on.clone(),
            (None, _) => Vec::new(),
        }
    }

    /// Finds the dependency cycles, each with its keys in order. A filed
    /// Task can depend on a DRAFT the plan promotes, so the walk leaves the
    /// plan.
    fn cycles(&mut self) {
        let mut done: BTreeSet<TaskKey> = BTreeSet::new();
        for task in &self.proposal.body.tasks {
            let root = task.urn.key();
            if done.contains(root) {
                continue;
            }
            let mut path = vec![(root.clone(), self.needs(root).into_iter())];
            while let Some((_, needs)) = path.last_mut() {
                let Some(next) = needs.next() else {
                    done.extend(path.pop().map(|(key, _)| key));
                    continue;
                };
                if done.contains(&next) {
                    continue;
                }
                if let Some(start) = path.iter().position(|(key, _)| *key == next) {
                    let keys: Vec<&str> = path[start..]
                        .iter()
                        .map(|(key, _)| key.as_str())
                        .chain([next.as_str()])
                        .collect();
                    self.findings.push(forbidden(
                        next.as_str(),
                        format!("the dependencies form a cycle: {}", keys.join(" -> ")),
                        "remove one of the dependencies",
                    ));
                    continue;
                }
                let needs = self.needs(&next).into_iter();
                path.push((next, needs));
            }
        }
    }

    /// The Tasks a child plan cancels, each once; a finding for one that is
    /// no PLANNED Task of the Milestone, that has a Run which has not ended,
    /// or that a remaining Task needs.
    fn dropped(&mut self) -> Vec<TaskKey> {
        let body = &self.proposal.body;
        let dropped: BTreeSet<&TaskKey> = body
            .dropped_tasks
            .iter()
            .map(|dropped| dropped.task_ref.key())
            .collect();
        for key in &dropped {
            let status = self.status(&EntityRef::Task((*key).clone()));
            let of_milestone = match self.index.row(EntityKind::Task, key.as_str()) {
                Some(EntityRow::Task(row)) => row.batch.as_ref().is_some_and(|batch| {
                    self.index.batch_milestone(batch.as_str()) == Some(&body.milestone.key)
                }),
                _ => false,
            };
            let planned = CurrentStatus::Known(EntityStatus::Task(TaskStatus::Planned));
            let problem = match status {
                Some(status) if status != planned => format!("is {}", spelled(&status)),
                Some(_) if of_milestone => {
                    self.unended_runs(key);
                    continue;
                }
                _ => format!("is no Task of {}", body.milestone.key),
            };
            self.findings.push(forbidden(
                key.as_str(),
                format!("{key} {problem}, and a plan drops only PLANNED Tasks of its Milestone"),
                "take the Task out of dropped_tasks",
            ));
        }
        let remaining: BTreeSet<&TaskKey> = self
            .live_tasks()
            .map(|row| &row.key)
            .chain(body.tasks.iter().map(|task| task.urn.key()))
            .filter(|key| !dropped.contains(key))
            .collect();
        for key in remaining {
            for needed in self.needs(key) {
                if dropped.contains(&needed) {
                    self.findings.push(forbidden(
                        needed.as_str(),
                        format!("the plan drops {needed}, and {key} depends on it"),
                        "drop the dependent Task too, or keep this one",
                    ));
                }
            }
        }
        dropped.into_iter().cloned().collect()
    }
}

/// The status of the submitted PlanRevision `key`.
fn status_of_plan(index: &Index, key: &PlanRevisionKey) -> Option<PlanRevisionStatus> {
    index.plan(key.as_str()).map(|(_, status)| status)
}

/// The key `urn` addresses, read as `K`; `None` for another kind.
fn key_of<K: FromStr>(urn: &Urn) -> Option<K> {
    urn.to_string().rsplit('/').next()?.parse().ok()
}

/// The path the write claim `claim` of the Task `key` names, or why it
/// names none a Task may write. A claim is compared as text, so only the
/// normal form of a path is one.
fn claimed(key: &TaskKey, claim: &str) -> Result<RepoPath, DomainError> {
    let refuse = |problem: &str, remediation: &str| {
        malformed(
            key.as_str(),
            format!("{key} claims {claim:?}, {problem}"),
            remediation,
        )
    };
    let normal = normal_form(claim);
    if normal.as_deref() == Some("") {
        return Err(refuse(
            "which is the whole repository",
            "claim the files and folders the Task writes",
        ));
    }
    if let Some(folder) = normal.as_deref().and_then(reserved) {
        return Err(forbidden(
            key.as_str(),
            format!("{key} claims {claim:?}, which lies in {folder}/"),
            "claim only files of the repository's own work",
        ));
    }
    if claim.contains(['*', '?']) {
        return Err(refuse(
            "and a claim is a plain path, not a pattern",
            "claim the folder, ending in /, or each file by its name",
        ));
    }
    if let Some(normal) = normal.filter(|normal| normal != claim) {
        return Err(refuse(
            &format!("which is not in normal form: {normal:?} is"),
            "claim the path in its normal form",
        ));
    }
    RepoPath::try_from(claim.to_owned()).map_err(|error| {
        malformed(
            key.as_str(),
            format!("{key} claims {error}"),
            "claim a path relative to the top of the repository",
        )
    })
}

/// `path` without its empty, `.` and `..` segments, empty for the top of
/// the repository; `None` for a path that names nothing under the top. A
/// folder keeps its `/` at the end.
fn normal_form(path: &str) -> Option<String> {
    let mut kept = Vec::new();
    if path.is_empty() || path.starts_with('/') {
        return None;
    }
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                kept.pop()?;
            }
            name => kept.push(name),
        }
    }
    let folder = path
        .rsplit('/')
        .next()
        .is_some_and(|last| matches!(last, "" | "." | ".."));
    let mut normal = kept.join("/");
    if folder && !kept.is_empty() {
        normal.push('/');
    }
    Some(normal)
}

/// The folder of git, at any depth, or of eawf that `path`, a path in
/// normal form, lies in. The case is ignored, as the file systems of macOS
/// and Windows ignore it.
fn reserved(path: &str) -> Option<&'static str> {
    let ea = Repo::EA_DIR_REL.trim_end_matches('/');
    let mut segments = path.split('/');
    if segments.clone().next()?.eq_ignore_ascii_case(ea) {
        return Some(ea);
    }
    segments
        .any(|segment| segment.eq_ignore_ascii_case(GIT_DIR))
        .then_some(GIT_DIR)
}

/// The upper-case name of `status`.
fn spelled(status: &CurrentStatus) -> &str {
    match status {
        CurrentStatus::Known(EntityStatus::Track(status)) => status.as_str(),
        CurrentStatus::Known(EntityStatus::Milestone(status)) => status.as_str(),
        CurrentStatus::Known(EntityStatus::Batch(status)) => status.as_str(),
        CurrentStatus::Known(EntityStatus::Task(status)) => status.as_str(),
        CurrentStatus::Known(EntityStatus::Run(status)) => status.as_str(),
        CurrentStatus::Legacy(raw) => raw,
    }
}

/// The finding of a Batch or Task key another one has.
fn taken(key: &str) -> DomainError {
    forbidden(
        key,
        format!("{key} is in use already"),
        "give the new Batch or Task a free key",
    )
}

/// A finding about `entity_ref` that the state of the repository makes.
fn forbidden(entity_ref: &str, message: String, remediation: &str) -> DomainError {
    finding(
        ErrorCode::TransitionGuardFailed,
        entity_ref,
        message,
        remediation,
    )
}

/// The ids that occur more than once in `ids`, each once, in order.
fn repeated<'a>(ids: impl Iterator<Item = &'a str>) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    ids.filter(|id| !seen.insert(*id)).collect()
}

/// A finding about a value of `entity_ref` that fails its form.
fn malformed(entity_ref: &str, message: String, remediation: &str) -> DomainError {
    finding(
        ErrorCode::SchemaValidationFailed,
        entity_ref,
        message,
        remediation,
    )
}

fn finding(code: ErrorCode, entity_ref: &str, message: String, remediation: &str) -> DomainError {
    DomainError {
        code,
        message,
        entity_ref: Some(entity_ref.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
    }
}
