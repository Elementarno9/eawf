//! The worker Run operations: dispatching a Task to a worker Run and
//! controlling the Run.
//!
//! `runtime.task.dispatch` resolves the Task's route on the repository's
//! effective settings, falls back past a driver that cannot start here,
//! records the new QUEUED Run under the request's key and starts its
//! supervisor; a route no worker can take is answered with the operator's
//! session instead. `runtime.run.control.request` passes a steer, an
//! interrupt or a cancel on to a live Run of this hub, and ends a cancelled
//! Run that has no worker itself.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::merge::{self, Effective};
use eawf_config::model::{
    AtLeastOne, ClaudeAuth, ClaudeDriver, CodexAuth, FallbackCause, JailProfile, Provider,
};
use eawf_jail::activity::Activity;
use eawf_jail::policy::Profile;
use eawf_jail::proxy::host::Host;
use eawf_layout::Repo;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::kind::DeclaredKind;
use eawf_model::plan::EffortBucket;
use eawf_model::run::{RunBinding, RunRecord};
use eawf_model::runtime_ops::{
    Dispatch, DriverFallback, FallbackDriver, RunControl, RunControlAnswer, RunControlKind,
    RunControlParams, SessionFallbackCause, TaskDispatchAnswer, TaskDispatchParams,
};
use eawf_model::status::{EntityRef, EntityStatus, Lifecycle as _, RunStatus};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, Driver, EntityCreated, EntityRow, LoginAuth, RequestStamp};
use serde::de::DeserializeOwned;

use super::domain::{refusal, refused, stamped};
use super::{Call, Method, Reply, result};
use crate::idempotency::prior;
use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded, is_terminal};
use crate::jail::egress::Egress;
use crate::jail::review::{self, ReviewerRun};
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::route::{self, Cause, Outcome, Role, RouteQuery, RouteSettings};
use crate::scheduler::queue;
use crate::server::Hub;
use crate::worker::login;
use crate::worker::supervise::{self, NotLaunchable, NotSent, Review, Sent, Start};

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: CONTROL,
        handler: control,
    },
    Method {
        name: DISPATCH,
        handler: dispatch,
    },
];

/// The dispatch operation.
const DISPATCH: &str = "runtime.task.dispatch";

/// The Run control operation.
const CONTROL: &str = "runtime.run.control.request";

/// The actor of the Run records a dispatch writes.
const HUB_ACTOR: &str = "hub";

fn dispatch(call: Call) -> Reply {
    Box::pin(async move {
        let (request, stamp) =
            stamped::<TaskDispatchParams>(DISPATCH, call.params, |r| &r.idempotency_key)?;
        match dispatched(&call.hub, request, stamp).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(DISPATCH, stop),
        }
    })
}

fn control(call: Call) -> Reply {
    Box::pin(async move {
        let (request, stamp) =
            stamped::<RunControlParams>(CONTROL, call.params, |r| &r.idempotency_key)?;
        match controlled(&call.hub, request, stamp).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(CONTROL, stop),
        }
    })
}

/// The settings a dispatch reads besides the routes.
pub(crate) struct Logins {
    pub(crate) claude: Option<ClaudeAuth>,
    pub(crate) codex: Option<CodexAuth>,
    pub(crate) driver: ClaudeDriver,
    pub(crate) profile: JailProfile,
    /// The token cap of every Task Run: `dispatch.helper_max_tokens`,
    /// the interim source until a Task's effort cap has a token rate.
    pub(crate) max_tokens: Option<u64>,
}

/// Dispatches the Task `request` names: replays an earlier dispatch under
/// the same key, answers a fall-back to the operator's session, or creates
/// the QUEUED Run and hands it to the admission queue, which starts its
/// supervisor once admission lets it.
///
/// # Errors
///
/// Refuses a Task that does not exist with `identity_not_found`; one with a
/// Run that has not ended with `child_scope_active`, as both would work in the
/// Task's one worktree; a setting that cannot be read with its load code; a
/// route no provider can take now with `run_admission_refused`, or
/// `driver_not_certified` when a driver of the route refused; a provider with
/// no login with `login_unset` or `login_missing`; a main checkout that holds
/// the operator's home, or a jail that cannot start, with `jail_unavailable`;
/// and a store failure with its code.
/// A Run the free memory cannot take now is refused with
/// `run_admission_refused` naming the queued Run, which stays queued.
async fn dispatched(
    hub: &Arc<Hub>,
    request: TaskDispatchParams,
    stamp: RequestStamp,
) -> Result<TaskDispatchAnswer, Refusal> {
    let task = request.task;
    let state = repo_for(hub, &request.cwd).await?;
    // The first check of a drive takes seconds, so the guard is not held for
    // it, and a request that starts no Run is answered before it.
    #[cfg(any(windows, test))]
    {
        let alone = state.mutating().await;
        let runs = state
            .load_runs_locked(&alone)
            .await
            .map_err(|error| store_refusal(&state, &error))?;
        if let Some(answer) = replayed(&state, &task, &stamp, runs)? {
            return Ok(answer);
        }
        let earlier = state.read(|index| runs_of(index, runs, &task));
        no_run_left(&task, &earlier)?;
        drop(alone);
        supervise::check_jail(&hub.workers, state.repo()).await;
    }
    let mut live = hub.workers.live_runs();
    let (alone, runs) = loop {
        let alone = state.mutating().await;
        let runs = state
            .load_runs_locked(&alone)
            .await
            .map_err(|error| store_refusal(&state, &error))?;
        if let Some(answer) = replayed(&state, &task, &stamp, runs)? {
            return Ok(answer);
        }
        let earlier = state.read(|index| runs_of(index, runs, &task));
        no_run_left(&task, &earlier)?;
        // The supervisor of a Run that ended may be about to write its
        // retry, which goes first; the Run is live until then.
        live.mark_unchanged();
        if !earlier
            .iter()
            .any(|(run, _)| hub.workers.is_live(state.project(), run))
        {
            break (alone, runs);
        }
        drop(alone);
        live.changed()
            .await
            .map_err(|error| Refusal::Internal(format!("the live Runs: {error}")))?;
    };
    let run = state.read(|index| next_run(index, runs))?;
    let start = match start_for(hub, &state, &task, run.clone()).await {
        Ok(start) => start,
        Err(NoStart::Refused(refusal)) => return Err(refusal),
        Err(NoStart::Session(cause)) => {
            if cause == Cause::LoginUnset {
                // Opening the question takes the repository's mutation
                // guard this dispatch holds.
                drop(alone);
                login::raise(hub, &request.cwd).await?;
            }
            if let Some(cause) = session_cause(cause) {
                return Ok(TaskDispatchAnswer {
                    task,
                    dispatch: Dispatch::Session(DriverFallback {
                        driver: FallbackDriver::Session,
                        cause,
                    }),
                    replayed: false,
                });
            }
            return Err(held(&task, cause));
        }
    };
    let record = RunRecord {
        key: run.clone(),
        binding: RunBinding::Task(task.clone()),
        status: RunStatus::Queued,
        exit_class: None,
        salvaged: false,
        retry_of: None,
        interrupted_cause: None,
        worktree_disposition: None,
    };
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::EntityCreated(EntityCreated {
                request: stamp,
                entity: EntityRow::Run(record),
            }),
        })
        .map_err(|error| store_refusal(&state, &error))?
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    let channels = hub.workers.register(&run, state.project());
    drop(alone);
    if start.route.fallback == Some(Cause::LoginUnset) {
        // The Run starts on the other provider whether or not the question
        // opens, so it does not wait for `claude auth status` either.
        let (hub, cwd) = (Arc::clone(hub), request.cwd);
        tokio::spawn(async move {
            if let Err(refusal) = login::raise(&hub, &cwd).await {
                tracing::error!(?refusal, "the login question was not raised");
            }
        });
    }
    hub.scheduler.submit(hub, state, start, channels).await?;
    Ok(TaskDispatchAnswer {
        task,
        dispatch: Dispatch::Run(run),
        replayed: false,
    })
}

/// The Runs that do the work of `task` with their status, in key order. A
/// reviewer Run only reads beside one of them, so it is not among them.
pub(crate) fn runs_of(index: &Index, runs: RunsLoaded, task: &TaskKey) -> Vec<(RunKey, RunStatus)> {
    index
        .created_rows()
        .filter_map(|row| match row {
            EntityRow::Run(row)
                if row.binding == RunBinding::Task(task.clone())
                    && !review::is_reviewer(index, &row.key, runs) =>
            {
                Some((row.key.clone(), run_status(index, &row.key, runs)?))
            }
            EntityRow::Run(_)
            | EntityRow::Task(_)
            | EntityRow::Track(_)
            | EntityRow::Milestone(_)
            | EntityRow::Batch(_) => None,
        })
        .collect()
}

/// Checks that each of `earlier`, the Runs of `task`, has ended.
///
/// # Errors
///
/// Refuses with `child_scope_active` naming the first that has not and how
/// to cancel it.
fn no_run_left(task: &TaskKey, earlier: &[(RunKey, RunStatus)]) -> Result<(), Refusal> {
    let Some((run, status)) = earlier.iter().find(|(_, status)| !is_terminal(*status)) else {
        return Ok(());
    };
    Err(refusal(
        ErrorCode::ChildScopeActive,
        run.as_str(),
        format!(
            "{task} has the Run {run}, which is {} and has not ended",
            status.as_str()
        ),
        &format!("wait until {run} ends, or cancel it with eawf run cancel {run}"),
    ))
}

/// Returns the answer of the earlier dispatch of `task` under the request
/// `stamp`; `None` when the request is new.
///
/// # Errors
///
/// Refuses a Task that does not exist with `identity_not_found`, and a key
/// used for another request as [`prior`] does.
fn replayed(
    state: &RepoState,
    task: &TaskKey,
    stamp: &RequestStamp,
    runs: RunsLoaded,
) -> Result<Option<TaskDispatchAnswer>, Refusal> {
    let receipt = state.read(|index| -> Result<_, Refusal> {
        let receipt = prior(index, stamp, runs)?;
        if receipt.is_none()
            && index
                .revision(EntityKind::Task, task.as_str(), runs)
                .is_none()
        {
            return Err(refusal(
                ErrorCode::IdentityNotFound,
                task.as_str(),
                format!("no Task has the key {task}"),
                "run eawf task list to see the Tasks",
            ));
        }
        Ok(receipt)
    })?;
    receipt
        .map(|receipt| {
            let run = receipt
                .entity_ref
                .parse()
                .map_err(|error| Refusal::Internal(format!("the dispatch receipt: {error}")))?;
            Ok(TaskDispatchAnswer {
                task: task.clone(),
                dispatch: Dispatch::Run(run),
                replayed: true,
            })
        })
        .transpose()
}

/// Why no Run of a Task can be launched now.
#[derive(Debug)]
pub(crate) enum NoStart {
    /// The route answers with the operator's session, for this cause.
    Session(Cause),
    /// The Task cannot be routed or launched; the refusal says why.
    Refused(Refusal),
}

impl From<Refusal> for NoStart {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

/// Resolves what the Run `run` of `task`, in the repository `state`,
/// launches on the repository's effective settings and `hub`'s workers,
/// falling back past a driver that cannot start here and past a fall-back
/// whose login is missing. Nothing is written.
///
/// Returns the Run's [`Start`], a first launch with no resume or retry.
///
/// # Errors
///
/// Returns [`NoStart::Session`] when the route answers with the
/// operator's session, and [`NoStart::Refused`] with the refusals
/// [`dispatched`] names for a setting, a route, a driver or a login.
pub(crate) async fn start_for(
    hub: &Hub,
    state: &RepoState,
    task: &TaskKey,
    run: RunKey,
) -> Result<Start, NoStart> {
    let ((kind, size), (title, prompt)) =
        state.read(|index| (task_kind_and_bucket(index, task), task_prompt(index, task)));
    let work = Work {
        activity: Activity::for_task(kind),
        role: Role::Executor,
        size,
        title,
        prompt,
        max_turns: None,
        review: None,
    };
    start_on(hub, state, task, run, work).await
}

/// Resolves what the reviewer Run `run`, in the repository `state`, launches
/// for the review `asked` describes and `review` awaits, as [`start_for`]
/// does for a Run of the Task: on the route of activity `review` and role
/// `reviewer`, within the turns `asked` names. Nothing is written.
///
/// # Errors
///
/// As [`start_for`].
pub(crate) async fn start_review(
    hub: &Hub,
    state: &RepoState,
    run: RunKey,
    asked: ReviewerRun,
    review: Review,
) -> Result<Start, NoStart> {
    let max_turns = AtLeastOne::try_from(i64::from(asked.max_turns))
        .map_err(|error| Refusal::Internal(format!("the turns of a review: {error}")))?;
    let work = Work {
        activity: Activity::Review,
        role: Role::Reviewer,
        size: None,
        title: format!("Review a call of {}", asked.requesting),
        prompt: asked.prompt,
        max_turns: Some(max_turns),
        review: Some(review),
    };
    start_on(hub, state, &asked.task, run, work).await
}

/// What one Run of a Task is started to do.
struct Work {
    activity: Activity,
    role: Role,
    /// The Task's effort bucket, where it picks the route.
    size: Option<EffortBucket>,
    title: String,
    prompt: String,
    /// The turn limit in place of the route's.
    max_turns: Option<AtLeastOne>,
    review: Option<Review>,
}

/// [`start_for`] for `work`.
///
/// # Errors
///
/// As [`start_for`].
async fn start_on(
    hub: &Hub,
    state: &RepoState,
    task: &TaskKey,
    run: RunKey,
    work: Work,
) -> Result<Start, NoStart> {
    let effective = effective(&hub.workers.user_config, state.repo())?;
    let settings = RouteSettings::read(&effective).map_err(|error| {
        refusal(
            ErrorCode::SchemaValidationFailed,
            task.as_str(),
            error.to_string(),
            "correct the routing setting, then dispatch again",
        )
    })?;
    let logins = logins(&effective).map_err(|message| {
        refusal(
            ErrorCode::SchemaValidationFailed,
            task.as_str(),
            message,
            "correct the setting, then dispatch again",
        )
    })?;
    let query = RouteQuery {
        activity: Some(route_activity(work.activity)),
        role: work.role,
        size: work.size,
        other_than: None,
    };
    let mut availability = hub.workers.availability();
    let mut not_launchable = None;
    let (launch, program, selector, auth) = loop {
        let resolution = route::resolve(&settings, &availability, &query);
        let outcome =
            resolution.outcomes.into_iter().next().ok_or_else(|| {
                Refusal::Internal("the matched selector holds no route".to_owned())
            })?;
        match outcome {
            Outcome::Launch(mut launch) => {
                if work.max_turns.is_some() {
                    launch.max_turns = work.max_turns;
                }
                supervise::checkout_checked(&hub.workers, state.repo()).map_err(Refusal::Domain)?;
                #[cfg(any(windows, test))]
                supervise::jail_checked(&hub.workers, state.repo()).map_err(Refusal::Domain)?;
                let prepared = supervise::prepare(
                    &hub.workers,
                    &launch,
                    logins.claude.unwrap_or(ClaudeAuth::None),
                    logins.driver,
                )
                .map_err(Refusal::Domain)?;
                match prepared {
                    Ok(program) => {
                        let auth = login_of(task, launch.provider, &logins)?;
                        // Each launch reads the credential anew; here it
                        // only has to be there.
                        match hub.workers.credential(launch.provider, auth) {
                            Ok(_) => break (launch, program, resolution.selector, auth),
                            // The route fell back to a provider that is not
                            // signed in here, so it goes on without it.
                            Err(missing) if launch.fallback.is_some() => {
                                tracing::warn!(
                                    task = task.as_str(),
                                    provider = ?launch.provider,
                                    error = missing.message,
                                    "a fall-back is skipped: its provider is not signed in"
                                );
                            }
                            Err(missing) => {
                                return Err(Refusal::Domain(DomainError {
                                    entity_ref: Some(task.as_str().to_owned()),
                                    ..missing
                                })
                                .into());
                            }
                        }
                    }
                    // An exposed home is what the operator has to repair, so
                    // no later driver's reason takes its place.
                    Err(unlaunchable) => {
                        if !matches!(not_launchable, Some(NotLaunchable::HomeExposed { .. })) {
                            not_launchable = Some(unlaunchable);
                        }
                    }
                }
                // A provider that cannot start here is held for this
                // dispatch, so the route falls back as for an uncertified
                // runtime.
                availability
                    .held
                    .push((launch.provider, FallbackCause::Unavailable));
            }
            Outcome::Session { cause } => return Err(NoStart::Session(cause)),
            Outcome::Held { cause } => {
                return Err(match not_launchable {
                    Some(NotLaunchable::Driver(driver)) => refusal(
                        ErrorCode::DriverNotCertified,
                        task.as_str(),
                        driver.to_string(),
                        "certify a worker runtime with eawf runtime certify, or run the Task in your session",
                    ),
                    Some(NotLaunchable::Sdk(missing)) => refusal(
                        ErrorCode::WorkerSdkMissing,
                        task.as_str(),
                        missing.to_string(),
                        "install the Claude worker SDK with eawf setup, or run the Task in your session",
                    ),
                    Some(exposed @ NotLaunchable::HomeExposed { .. }) => refusal(
                        ErrorCode::DriverNotCertified,
                        task.as_str(),
                        exposed.to_string(),
                        "move the program into a folder of its own, then dispatch again",
                    ),
                    Some(script @ NotLaunchable::CodexScript { .. }) => refusal(
                        ErrorCode::DriverNotCertified,
                        task.as_str(),
                        script.to_string(),
                        "put the folder of codex.exe on the PATH the hub starts with, then restart the hub",
                    ),
                    None => held(task, cause),
                }
                .into());
            }
        }
    };
    Ok(Start {
        run,
        task: task.clone(),
        // A Task row carries no Batch yet, and a plan that would bind its
        // Tasks to Batches cannot be applied, so no Run knows its Batch.
        batch: None,
        title: work.title,
        driver: (launch.provider == Provider::Claude).then_some(match logins.driver {
            ClaudeDriver::Sdk => Driver::Sdk,
            ClaudeDriver::Cli => Driver::Cli,
        }),
        route: launch,
        selector,
        auth,
        activity: work.activity,
        profile: match logins.profile {
            JailProfile::Strict => Profile::Strict,
            JailProfile::Standard => Profile::Standard,
            JailProfile::Trusting => Profile::Trusting,
        },
        egress: egress(&effective, state.repo(), task).await?,
        program,
        prompt: work.prompt,
        token_cap: logins.max_tokens,
        resume: None,
        limited: false,
        opened: None,
        retry_of: None,
        review: work.review,
    })
}

/// Sends the control `request` names to its live Run. A cancel ends a Run
/// that has no worker at once: one that waits for admission, a QUEUED one
/// this hub could not launch after a restart, and one whose record alone
/// says RUNNING.
///
/// # Errors
///
/// Refuses a key that sent another request with `idempotency_conflict`;
/// a Run that is not live on this hub with `illegal_transition`, naming
/// its status, but for a cancel that [`cancelled`] acts on; an unknown Run
/// with `identity_not_found`; and a store failure with its code.
async fn controlled(
    hub: &Arc<Hub>,
    request: RunControlParams,
    stamp: RequestStamp,
) -> Result<RunControlAnswer, Refusal> {
    let state = repo_for(hub, &request.cwd).await?;
    let runs = state
        .load_runs()
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    let kind = request.control.kind();
    let run = request.run;
    if state.read(|index| prior(index, &stamp, runs))?.is_some() {
        // The record that answered the request is a move of this Run.
        let status = state
            .read(|index| run_status(index, &run, runs))
            .ok_or_else(|| {
                Refusal::Internal(format!("{run} answered a control but has no status"))
            })?;
        return Ok(RunControlAnswer {
            status,
            run,
            control: kind,
            replayed: true,
        });
    }
    let sent = if kind == RunControlKind::Cancel {
        cancelled(hub, &state, &run, &stamp).await?
    } else {
        hub.workers
            .control(&run, state.project(), &stamp, request.control)
            .await
    };
    match sent {
        Ok(sent) => Ok(RunControlAnswer {
            run,
            control: kind,
            status: sent.status,
            replayed: sent.replayed,
        }),
        Err(NotSent::Conflict) => Err(refusal(
            ErrorCode::IdempotencyConflict,
            run.as_str(),
            format!(
                "idempotency key {} sent another control to {run}",
                stamp.idempotency_key
            ),
            "send a new idempotency key for a new request",
        )),
        Err(NotSent::NotLive) => Err(match state.read(|index| run_status(index, &run, runs)) {
            Some(status) => refusal(
                ErrorCode::IllegalTransition,
                run.as_str(),
                format!("{run} is {status:?} and not live on this hub, so it takes no control"),
                match status {
                    // Its hub was killed, or lost it.
                    RunStatus::Running => "restart the hub, which ends the Run or resumes it",
                    RunStatus::Queued
                    | RunStatus::Suspended
                    | RunStatus::Interrupted
                    | RunStatus::Completed
                    | RunStatus::Failed
                    | RunStatus::Cancelled => {
                        "control a live Run; eawf run show names a Run's status"
                    }
                },
            ),
            None => refusal(
                ErrorCode::IdentityNotFound,
                run.as_str(),
                format!("no Run has the key {run}"),
                "run eawf run list to see the Runs",
            ),
        }),
    }
}

/// Cancels the Run `run` of `state`, requested as `stamp`: a live one
/// through its controls, a waiting one by ending it here, and a QUEUED,
/// INTERRUPTED or RUNNING one no part of this hub holds by ending it in the
/// store, once the Run home it kept is gone. The worktree of its Task stays
/// as it is, as after the cancel of a live Run.
///
/// A RUNNING one is left alone while a process of it may still be there, as
/// [`queue::is_worker_gone`] says.
///
/// Returns what the cancel reached, or why it reached nothing.
///
/// # Errors
///
/// Refuses with the code of a store failure.
async fn cancelled(
    hub: &Arc<Hub>,
    state: &RepoState,
    run: &RunKey,
    stamp: &RequestStamp,
) -> Result<Result<Sent, NotSent>, Refusal> {
    let refused = |error: StoreError| store_refusal(state, &error);
    let send = || {
        hub.workers
            .send(run, state.project(), stamp, RunControl::Cancel)
    };
    let mut live = hub.workers.live_runs();
    let mut sending = send();
    let mut is_worker_gone = false;
    while matches!(sending, Err(NotSent::NotLive)) {
        // A Run registers under the guard, so one that is not live here
        // stays so until the guard drops.
        let alone = state.mutating().await;
        live.mark_unchanged();
        sending = send();
        if !matches!(sending, Err(NotSent::NotLive)) {
            break;
        }
        let runs = state.load_runs_locked(&alone).await.map_err(refused)?;
        let status = state.read(|index| run_status(index, run, runs));
        if let Some(status) = status
            && state.read(|index| prior(index, stamp, runs))?.is_some()
        {
            // The same request ended it while this one waited.
            return Ok(Ok(Sent {
                status,
                replayed: true,
            }));
        }
        match status {
            // Its supervisor takes no control any more, but may still write
            // its ending or hand its Run home to a retry.
            Some(RunStatus::Running) if hub.workers.is_live(state.project(), run) => {
                drop(alone);
                live.changed()
                    .await
                    .map_err(|error| Refusal::Internal(format!("the live Runs: {error}")))?;
                continue;
            }
            // It stays without a supervisor when the guard drops: only a Run
            // that waits to start or to resume gets one.
            Some(RunStatus::Running) if !is_worker_gone => {
                drop(alone);
                is_worker_gone = queue::is_worker_gone(&hub.workers, state.project(), run).await;
                if !is_worker_gone {
                    break;
                }
                continue;
            }
            Some(RunStatus::Queued | RunStatus::Interrupted | RunStatus::Running) => {}
            Some(
                RunStatus::Suspended
                | RunStatus::Completed
                | RunStatus::Failed
                | RunStatus::Cancelled,
            )
            | None => break,
        }
        hub.workers.remove_run_home(state.project(), run).await;
        let status = queue::cancel_unstarted(state, &alone, run, Some(stamp))
            .await
            .map_err(refused)?;
        queue::clear(state, run, "was cancelled").await;
        return Ok(Ok(Sent {
            status,
            replayed: false,
        }));
    }
    let sending = match sending {
        Ok(sending) => sending,
        Err(not_sent) => return Ok(Err(not_sent)),
    };
    hub.scheduler.end_cancelled(hub).await;
    Ok(Ok(sending.settled().await))
}

/// The declared kind and effort bucket of `task`: its created row's, else
/// `legacy` and no bucket for an imported Task.
fn task_kind_and_bucket(index: &Index, task: &TaskKey) -> (DeclaredKind, Option<EffortBucket>) {
    index
        .created_rows()
        .find_map(|row| match row {
            EntityRow::Task(row) if row.key == *task => Some((row.kind, row.effort_bucket)),
            EntityRow::Task(_)
            | EntityRow::Track(_)
            | EntityRow::Milestone(_)
            | EntityRow::Batch(_)
            | EntityRow::Run(_) => None,
        })
        .unwrap_or((DeclaredKind::Legacy, None))
}

/// The title of `task` and the first message of its Run, its title and
/// intent, as the Task was created; the key stands for both when no row
/// names it.
fn task_prompt(index: &Index, task: &TaskKey) -> (String, String) {
    index
        .created_rows()
        .find_map(|row| match row {
            EntityRow::Task(row) if row.key == *task => Some((
                row.title.clone(),
                format!("{}\n\n{}", row.title, row.intent),
            )),
            EntityRow::Task(_)
            | EntityRow::Track(_)
            | EntityRow::Milestone(_)
            | EntityRow::Batch(_)
            | EntityRow::Run(_) => None,
        })
        .unwrap_or_else(|| (task.as_str().to_owned(), task.as_str().to_owned()))
}

/// The status of `run`, `None` when no record names it.
pub(crate) fn run_status(index: &Index, run: &RunKey, runs: RunsLoaded) -> Option<RunStatus> {
    match index.status(&EntityRef::Run(run.clone()), runs)? {
        CurrentStatus::Known(EntityStatus::Run(status)) => Some(status),
        CurrentStatus::Known(
            EntityStatus::Task(_)
            | EntityStatus::Track(_)
            | EntityStatus::Milestone(_)
            | EntityStatus::Batch(_),
        )
        | CurrentStatus::Legacy(_) => None,
    }
}

/// The next Run key: one above the highest key any record names.
///
/// # Errors
///
/// Answers [`Refusal::Internal`] past `RUN-99999999`.
pub(crate) fn next_run(index: &Index, runs: RunsLoaded) -> Result<RunKey, Refusal> {
    let highest = index
        .runs(runs)
        .filter_map(|(key, _)| key.strip_prefix("RUN-")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    let mut number = highest + 1;
    loop {
        let key = format!("RUN-{number:08}");
        let run: RunKey = key
            .parse()
            .map_err(|error| Refusal::Internal(format!("no Run key is left: {error}")))?;
        // An imported Run names its key in a legacy row only.
        if index.revision(EntityKind::Run, &key, runs).is_none() {
            return Ok(run);
        }
        number += 1;
    }
}

/// The refusal of a route no provider can take now.
fn held(task: &TaskKey, cause: Cause) -> Refusal {
    refusal(
        ErrorCode::RunAdmissionRefused,
        task.as_str(),
        format!("no provider can take {task} now: {cause:?}"),
        "dispatch again once a provider's login or runtime is back",
    )
}

/// The fall-back cause of a session answer; `None` for a cause that only
/// holds a route.
const fn session_cause(cause: Cause) -> Option<SessionFallbackCause> {
    match cause {
        Cause::LoginUnset => Some(SessionFallbackCause::LoginUnset),
        Cause::LoginNone => Some(SessionFallbackCause::LoginNone),
        Cause::Unavailable => Some(SessionFallbackCause::Unavailable),
        Cause::RateLimited | Cause::Entitlement => None,
    }
}

/// The login kind of `provider`'s Runs, for the Run record and for the
/// credential of each launch.
///
/// # Errors
///
/// Refuses with `login_unset` when the provider's login is unset or
/// `none`; the route has sent such a provider to the session already.
pub(crate) fn login_of(
    task: &TaskKey,
    provider: Provider,
    logins: &Logins,
) -> Result<LoginAuth, Refusal> {
    let auth = match provider {
        Provider::Claude => match logins.claude {
            Some(ClaudeAuth::Subscription) => Some(LoginAuth::Subscription),
            Some(ClaudeAuth::ApiKey) => Some(LoginAuth::ApiKey),
            Some(ClaudeAuth::None) | None => None,
        },
        Provider::Codex => logins.codex.map(|auth| match auth {
            CodexAuth::Subscription => LoginAuth::Subscription,
            CodexAuth::ApiKey => LoginAuth::ApiKey,
        }),
    };
    auth.ok_or_else(|| {
        refusal(
            ErrorCode::LoginUnset,
            task.as_str(),
            format!("{task} routes to a provider with no login"),
            "answer the login question with a command that eawf question list prints for it, then dispatch again",
        )
    })
}

/// The routing activity of a Task Run of the jail activity `activity`.
pub(crate) const fn route_activity(activity: Activity) -> route::Activity {
    match activity {
        Activity::Research => route::Activity::Research,
        Activity::Plan => route::Activity::Plan,
        Activity::Design => route::Activity::Design,
        Activity::Implement | Activity::None => route::Activity::Implement,
        Activity::Test => route::Activity::Test,
        Activity::Review => route::Activity::Review,
        Activity::Integrate => route::Activity::Integrate,
        Activity::Commit => route::Activity::Commit,
        Activity::Release => route::Activity::Release,
        Activity::Deploy => route::Activity::Deploy,
        Activity::Operate => route::Activity::Operate,
    }
}

/// The effective settings of the repository `repo` with the user file
/// `user_config`; an absent layer file counts as empty.
///
/// # Errors
///
/// Refuses a layer file the loader refuses with its code, and answers
/// [`Refusal::Internal`] for a file that exists but cannot be read.
pub(crate) fn effective(user_config: &Path, repo: &Repo) -> Result<Effective, Refusal> {
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Refusal::Internal(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    };
    let user = read(user_config)?;
    let repository = read(&repo.config())?;
    let local = read(&repo.main_root.join(Repo::LOCAL_CONFIG_REL))?;
    let inputs = LayerInputs {
        user: layer("user config.toml", user.as_deref()),
        repository: layer(Repo::CONFIG_REL, repository.as_deref()),
        local: layer(Repo::LOCAL_CONFIG_REL, local.as_deref()),
    };
    let layers = load::layers(&CATALOGUE, &inputs).map_err(|error| {
        Refusal::Domain(eawf_model::error::DomainError {
            code: error.code(),
            message: error.to_string(),
            entity_ref: None,
            guard: None,
            remediation: "correct the named setting, then retry".to_owned(),
        })
    })?;
    Ok(merge::resolve(&CATALOGUE, &layers, &BTreeMap::new()))
}

/// The layer input of the file labelled `file` holding `text`, when it
/// exists.
fn layer<'a>(file: &'a str, text: Option<&'a str>) -> Option<LayerText<'a>> {
    text.map(|text| LayerText { file, text })
}

/// Reads the login, driver and jail settings of `effective`.
///
/// # Errors
///
/// Returns the message of a key whose value does not have its type, or of
/// a key with a built-in value that is unset.
pub(crate) fn logins(effective: &Effective) -> Result<Logins, String> {
    Ok(Logins {
        claude: setting(effective, "accounts.claude.auth")?,
        codex: setting(effective, "accounts.codex.auth")?,
        driver: setting(effective, "providers.claude.driver")?
            .ok_or("providers.claude.driver is unset")?,
        profile: setting(effective, "jail.profile")?.ok_or("jail.profile is unset")?,
        max_tokens: setting(effective, "dispatch.helper_max_tokens")?,
    })
}

/// Reads what the egress proxies of a Run of `task` in `repo` and of its
/// gate decide with: the hosts of `origin` and the effective
/// `network.allow.run` and `network.allow.gate`.
///
/// # Errors
///
/// Refuses a `network.allow` key that is not a list of host patterns with
/// `schema_validation_failed`, and answers [`Refusal::Internal`] with
/// git's text when git cannot read `origin`, as a Run started then could
/// reach its hosts.
async fn egress(effective: &Effective, repo: &Repo, task: &TaskKey) -> Result<Egress, Refusal> {
    let hosts = |key| {
        setting(effective, key)
            .map(Option::unwrap_or_default)
            .map_err(|message| {
                refusal(
                    ErrorCode::SchemaValidationFailed,
                    task.as_str(),
                    message,
                    "correct the setting, then dispatch again",
                )
            })
    };
    let granted = hosts("network.allow.run")?;
    let gate_granted = hosts("network.allow.gate")?;
    let unread =
        |error: String| Refusal::Internal(format!("the origin of the repository: {error}"));
    let main = repo.main_root.clone();
    let origin = tokio::task::spawn_blocking(move || eawf_git::repo::origin_hosts(&main))
        .await
        .map_err(|error| unread(error.to_string()))?
        .map_err(|error| unread(error.to_string()))?;
    Ok(Egress {
        // A host that does not canonicalise is refused by the proxy as
        // malformed, so it needs no rule of its own.
        git_remote: origin.iter().filter_map(|host| Host::parse(host)).collect(),
        granted,
        gate_granted,
    })
}

/// Reads `key` of `effective` as `T`; `None` when no layer sets it and it
/// has no built-in value.
fn setting<T: DeserializeOwned>(effective: &Effective, key: &str) -> Result<Option<T>, String> {
    effective
        .settings
        .get(key)
        .and_then(|resolved| resolved.value.clone())
        .map(|value| {
            value
                .try_into()
                .map_err(|error| format!("{key} cannot be read: {error}"))
        })
        .transpose()
}

/// The refusal of a store failure while the dispatch of `state` wrote.
fn store_refusal(state: &RepoState, error: &StoreError) -> Refusal {
    refusal(
        error.code(),
        &state.project().to_string(),
        error.to_string(),
        "nothing was written; retry, and run eawf doctor if it fails again",
    )
}
