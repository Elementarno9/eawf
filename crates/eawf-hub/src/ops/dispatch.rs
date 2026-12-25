//! The worker Run operations: dispatching a Task to a worker Run and
//! controlling the Run.
//!
//! `runtime.task.dispatch` resolves the Task's route on the repository's
//! effective settings, falls back past a driver that cannot start here,
//! records the new QUEUED Run under the request's key and starts its
//! supervisor; a route no worker can take is answered with the operator's
//! session instead. `runtime.run.control.request` passes a steer, an
//! interrupt or a cancel on to a live Run of this hub.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::merge::{self, Effective};
use eawf_config::model::{
    ClaudeAuth, ClaudeDriver, CodexAuth, FallbackCause, JailProfile, Provider,
};
use eawf_jail::activity::Activity;
use eawf_jail::credential::{self, Credential, CredentialError, Login};
use eawf_jail::policy::Profile;
use eawf_jail::proxy::host::Host;
use eawf_layout::Repo;
use eawf_model::error::ErrorCode;
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::kind::DeclaredKind;
use eawf_model::plan::EffortBucket;
use eawf_model::run::{RunBinding, RunRecord};
use eawf_model::runtime_ops::{
    Dispatch, DriverFallback, FallbackDriver, RunControlAnswer, RunControlParams,
    SessionFallbackCause, TaskDispatchAnswer, TaskDispatchParams,
};
use eawf_model::status::{EntityRef, EntityStatus, RunStatus};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, Driver, EntityCreated, EntityRow, LoginAuth, RequestStamp};
use serde::de::DeserializeOwned;

use super::domain::{refusal, refused, stamped};
use super::{Call, Method, Reply, result};
use crate::idempotency::prior;
use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded};
use crate::jail::egress::Egress;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::route::{self, Cause, Outcome, Role, RouteQuery, RouteSettings};
use crate::server::Hub;
use crate::worker::login;
use crate::worker::supervise::{self, NotLaunchable, NotSent, Start};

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
/// Refuses a Task that does not exist with `identity_not_found`; a
/// setting that cannot be read with its load code; a route no provider can
/// take now with `run_admission_refused`, or `driver_not_certified` when
/// a driver of the route refused; a provider with no login with
/// `login_unset` or `login_missing`; and a store failure with its code.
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
        drop(alone);
        supervise::check_jail(&hub.workers, state.repo()).await;
    }
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    if let Some(answer) = replayed(&state, &task, &stamp, runs)? {
        return Ok(answer);
    }
    let run = state.read(|index| next_run(index, runs))?;
    let start = match start_for(hub, &state, &task, run.clone()) {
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
    let channels = hub.workers.register(run.clone(), state.project().clone());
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
pub(crate) fn start_for(
    hub: &Hub,
    state: &RepoState,
    task: &TaskKey,
    run: RunKey,
) -> Result<Start, NoStart> {
    let ((kind, size), (title, prompt)) =
        state.read(|index| (task_kind_and_bucket(index, task), task_prompt(index, task)));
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
    let activity = Activity::for_task(kind);
    let query = RouteQuery {
        activity: Some(route_activity(activity)),
        role: Role::Executor,
        size,
        other_than: None,
    };
    let mut availability = hub.workers.availability();
    let mut not_launchable = None;
    let (launch, program, selector, auth, credential) = loop {
        let resolution = route::resolve(&settings, &availability, &query);
        let outcome =
            resolution.outcomes.into_iter().next().ok_or_else(|| {
                Refusal::Internal("the matched selector holds no route".to_owned())
            })?;
        match outcome {
            Outcome::Launch(launch) => {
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
                        let (auth, login) = login_of(task, launch.provider, &logins)?;
                        let credential = Credential::resolve(
                            jail_provider(launch.provider),
                            login,
                            &hub.workers.env,
                            &hub.workers.operator_home,
                        );
                        match credential {
                            Ok(credential) => {
                                break (launch, program, resolution.selector, auth, credential);
                            }
                            // The route fell back to a provider that is not
                            // signed in here, so it goes on without it.
                            Err(CredentialError::LoginMissing { .. })
                                if launch.fallback.is_some() => {}
                            Err(error @ CredentialError::LoginMissing { .. }) => {
                                return Err(refusal(
                                    ErrorCode::LoginMissing,
                                    task.as_str(),
                                    error.to_string(),
                                    "sign in with the provider's own program, then dispatch again",
                                )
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
        title,
        driver: (launch.provider == Provider::Claude).then_some(match logins.driver {
            ClaudeDriver::Sdk => Driver::Sdk,
            ClaudeDriver::Cli => Driver::Cli,
        }),
        route: launch,
        selector,
        auth,
        activity,
        profile: match logins.profile {
            JailProfile::Strict => Profile::Strict,
            JailProfile::Standard => Profile::Standard,
            JailProfile::Trusting => Profile::Trusting,
        },
        credential,
        egress: egress(&effective, state.repo(), task)?,
        program,
        prompt,
        token_cap: logins.max_tokens,
        resume: None,
        limited: false,
        retry_of: None,
    })
}

/// Sends the control `request` names to its live Run.
///
/// # Errors
///
/// Refuses a key that sent another request with `idempotency_conflict`;
/// a Run that is not live on this hub with `illegal_transition`, naming
/// its status; an unknown Run with `identity_not_found`; and a store
/// failure with its code.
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
    match hub
        .workers
        .control(&run, state.project(), &stamp, request.control)
        .await
    {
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
                "control a live Run; eawf run show names a Run's status",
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
fn run_status(index: &Index, run: &RunKey, runs: RunsLoaded) -> Option<RunStatus> {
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
/// jail's credential.
///
/// # Errors
///
/// Refuses with `login_unset` when the provider's login is unset or
/// `none`; the route has sent such a provider to the session already.
pub(crate) fn login_of(
    task: &TaskKey,
    provider: Provider,
    logins: &Logins,
) -> Result<(LoginAuth, Login), Refusal> {
    let login = match provider {
        Provider::Claude => match logins.claude {
            Some(ClaudeAuth::Subscription) => Some(Login::Subscription),
            Some(ClaudeAuth::ApiKey) => Some(Login::ApiKey),
            Some(ClaudeAuth::None) | None => None,
        },
        Provider::Codex => logins.codex.map(|auth| match auth {
            CodexAuth::Subscription => Login::Subscription,
            CodexAuth::ApiKey => Login::ApiKey,
        }),
    };
    match login {
        Some(Login::Subscription) => Ok((LoginAuth::Subscription, Login::Subscription)),
        Some(Login::ApiKey) => Ok((LoginAuth::ApiKey, Login::ApiKey)),
        None => Err(refusal(
            ErrorCode::LoginUnset,
            task.as_str(),
            format!("{task} routes to a provider with no login"),
            "answer the login question, then dispatch again",
        )),
    }
}

pub(crate) const fn jail_provider(provider: Provider) -> credential::Provider {
    match provider {
        Provider::Claude => credential::Provider::Claude,
        Provider::Codex => credential::Provider::Codex,
    }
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

/// Reads what the egress proxy of a Run of `task` in `repo` decides with:
/// the host of `origin` and the effective `network.allow.run`.
///
/// # Errors
///
/// Refuses a `network.allow.run` that is not a list of host patterns with
/// `schema_validation_failed`, and answers [`Refusal::Internal`] when git
/// cannot be started.
fn egress(effective: &Effective, repo: &Repo, task: &TaskKey) -> Result<Egress, Refusal> {
    let granted = setting(effective, "network.allow.run")
        .map_err(|message| {
            refusal(
                ErrorCode::SchemaValidationFailed,
                task.as_str(),
                message,
                "correct the setting, then dispatch again",
            )
        })?
        .unwrap_or_default();
    let origin = eawf_git::repo::origin_host(&repo.main_root)
        .map_err(|error| Refusal::Internal(format!("the origin of the repository: {error}")))?;
    Ok(Egress {
        // A host that does not canonicalise is refused by the proxy as
        // malformed, so it needs no rule of its own.
        git_remote: origin.as_deref().and_then(Host::parse),
        granted,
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
