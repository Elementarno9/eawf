//! Classifying a Run's ending, with its one retry or salvage turn.
//!
//! The supervisor feeds each provider message a worker forwards to an
//! [`Observed`]. Once the worker is gone, [`classify`] reads the Run's exit
//! class from it, from the hub's own stop of the worker and from how the
//! process exited. [`after`] then decides what follows: one salvage turn
//! for a cap ending, one retry Run for an infrastructure ending, and a
//! notice in place of a second retry. No model decides any of it.

use std::collections::BTreeSet;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

use eawf_config::model::{ClaudeAuth, CodexAuth, Provider};
use eawf_layout::{Repo, RuntimeKind};
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::run::{ExitPolicy, RunBinding, RunExitClass, RunRecord};
use eawf_model::status::{RunStatus, TaskStatus};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_model::worker::{AuthSource, Denied, Refusal, RefusalTier};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{self, Body, EntityCreated, EntityRow, LoginAuth, Payload, RequestStamp};
use serde_json::{Value, json};

use crate::notice::{self, Cause};
use crate::ops::dispatch::{self, next_run};
use crate::repo_state::RepoState;
use crate::worker::task_status::task_status;

/// The one message of a salvage turn.
pub(crate) const SALVAGE_MESSAGE: &str = "Report now. End with the AgentReport for the work done so far; mark every criterion you did not finish as not_attempted. Make no tool call.";

/// The rule that refuses every tool call of a salvage turn.
const TOOLS_OFF_RULE: &str = "salvage.tools_off";

/// The operation a retry Run's creation is filed under, as a dispatch of
/// its Task.
const RETRY_OPERATION: &str = "runtime.task.dispatch";

/// The actor of the retry Run's record.
const HUB_ACTOR: &str = "hub";

/// The assistant message errors that mean the provider refused the login.
const LOGIN_ERRORS: [&str; 3] = [
    "authentication_failed",
    "oauth_org_not_allowed",
    "account_on_hold",
];

/// The provider result subtypes the exit table names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultSubtype {
    Success,
    ErrorDuringExecution,
    ErrorMaxTurns,
    ErrorMaxBudgetUsd,
    ErrorMaxStructuredOutputRetries,
}

impl ResultSubtype {
    /// Reads the subtype `name`; `None` for one the exit table does not
    /// name, which leaves the class to the process's exit.
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "success" => Self::Success,
            "error_during_execution" => Self::ErrorDuringExecution,
            "error_max_turns" => Self::ErrorMaxTurns,
            "error_max_budget_usd" => Self::ErrorMaxBudgetUsd,
            "error_max_structured_output_retries" => Self::ErrorMaxStructuredOutputRetries,
            _ => return None,
        })
    }
}

/// What the provider messages of one worker attempt say about its ending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Observed {
    /// The subtype of the last `result` message.
    result: Option<ResultSubtype>,
    /// Whether a rate limit refused a turn: a rejected `rate_limit_event`
    /// or an assistant error `rate_limit`.
    rate_limited: bool,
    /// Whether an assistant error refused the login.
    login_refused: bool,
    /// The input and output tokens of every model reply so far, the hub's
    /// own tally against the Run's token cap.
    tokens: u64,
    /// The ids of the replies counted. Claude Code writes one assistant
    /// message for each block of a reply, each with the usage of the whole.
    replies: BTreeSet<String>,
}

impl Observed {
    /// Takes in the provider message `payload`. A message of a kind the
    /// exit table does not name changes nothing.
    pub(crate) fn event(&mut self, payload: &Value) {
        match payload.get("type").and_then(Value::as_str) {
            Some("result") => {
                self.result = payload
                    .get("subtype")
                    .and_then(Value::as_str)
                    .and_then(ResultSubtype::parse);
            }
            Some("rate_limit_event") => {
                let status = payload
                    .get("rate_limit_info")
                    .and_then(|info| info.get("status"))
                    .and_then(Value::as_str);
                self.rate_limited |= status == Some("rejected");
            }
            Some("assistant") => {
                match payload.get("error").and_then(Value::as_str) {
                    Some("rate_limit") => self.rate_limited = true,
                    Some(error) if LOGIN_ERRORS.contains(&error) => self.login_refused = true,
                    Some(_) | None => {}
                }
                let message = payload.get("message");
                let id = message.and_then(|message| message.get("id")?.as_str());
                if id.is_some_and(|id| !self.replies.insert(id.to_owned())) {
                    return;
                }
                let usage = message.and_then(|message| message.get("usage"));
                let count = |field: &str| {
                    usage
                        .and_then(|usage| usage.get(field))
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                };
                self.tokens = self
                    .tokens
                    .saturating_add(count("input_tokens"))
                    .saturating_add(count("output_tokens"));
            }
            Some(_) | None => {}
        }
    }

    /// Returns whether the tally has passed the token cap `cap`.
    pub(crate) fn past(&self, cap: Option<u64>) -> bool {
        cap.is_some_and(|cap| self.tokens > cap)
    }
}

/// What the exit status of a worker process says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// It exited with success.
    Success,
    /// It exited with an error status, or its status is not known.
    Failure,
    /// A signal ended it.
    Signal,
}

#[cfg(unix)]
impl From<std::process::ExitStatus> for Ended {
    /// The jail and its relay report a worker a signal ended as 128 plus
    /// the signal, as a shell does, so such a status is a signal too.
    fn from(status: std::process::ExitStatus) -> Self {
        match status.code() {
            Some(0) => Self::Success,
            None | Some(129..=192) => Self::Signal,
            Some(_) => Self::Failure,
        }
    }
}

#[cfg(windows)]
impl From<std::process::ExitStatus> for Ended {
    fn from(status: std::process::ExitStatus) -> Self {
        if status.success() {
            Self::Success
        } else {
            Self::Failure
        }
    }
}

/// How a worker process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// With success.
    Success,
    /// With an error status or a signal.
    Failure,
    /// Killed out of memory, as its cgroup reports.
    OutOfMemory,
}

impl Exit {
    /// Returns how a worker with the exit status `ended` ended, given
    /// whether its Run's scope counted an out-of-memory kill. The kernel
    /// kills by a signal, so a worker that exited with a status of its own
    /// outlived the kill of another process of its Run.
    pub(crate) const fn of(ended: Ended, oom_killed: bool) -> Self {
        match ended {
            Ended::Success => Self::Success,
            Ended::Signal if oom_killed => Self::OutOfMemory,
            Ended::Signal | Ended::Failure => Self::Failure,
        }
    }
}

/// Why the hub stopped a worker before it ended by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// It wrote a line the protocol does not admit.
    ProtocolViolation,
    /// Its `hello` named another login than the configured one.
    AuthMismatch,
    /// Its tokens passed the Run's token cap.
    TokenCap,
    /// It took the last turn of the Run's turn limit and needed another.
    TurnCap,
    /// A cancel ended it.
    Cancelled,
}

/// Returns the exit class of a worker attempt that the hub stopped for
/// `stop`, that sent a valid report when `report`, whose provider messages
/// are `observed` and whose process ended as `exit`; `None` when the
/// report stands.
pub(crate) fn classify(
    stop: Option<Stop>,
    report: bool,
    observed: &Observed,
    exit: Exit,
) -> Option<RunExitClass> {
    if let Some(stop) = stop {
        return Some(match stop {
            Stop::ProtocolViolation => RunExitClass::ProtocolViolation,
            Stop::AuthMismatch => RunExitClass::AuthMismatch,
            Stop::TokenCap => RunExitClass::BudgetCap,
            Stop::TurnCap => RunExitClass::TurnCap,
            Stop::Cancelled => RunExitClass::Cancelled,
        });
    }
    if report {
        return None;
    }
    Some(if exit == Exit::OutOfMemory {
        RunExitClass::Oom
    } else if observed.rate_limited {
        RunExitClass::RateLimited
    } else if observed.login_refused {
        RunExitClass::LoginExpired
    } else {
        match observed.result {
            Some(ResultSubtype::Success) => RunExitClass::NoReport,
            Some(ResultSubtype::ErrorDuringExecution) => RunExitClass::Crash,
            Some(ResultSubtype::ErrorMaxTurns) => RunExitClass::TurnCap,
            Some(ResultSubtype::ErrorMaxBudgetUsd) => RunExitClass::BudgetCap,
            Some(ResultSubtype::ErrorMaxStructuredOutputRetries) => RunExitClass::SchemaRetry,
            None if exit == Exit::Success => RunExitClass::NoReport,
            None => RunExitClass::Crash,
        }
    })
}

/// How a Run ends: its status, exit class and whether a salvage turn
/// produced its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settled {
    /// The ending status.
    pub status: RunStatus,
    /// The exit class; `None` when the Run's own report validated.
    pub exit_class: Option<RunExitClass>,
    /// Whether a salvage turn produced the report.
    pub salvaged: bool,
}

/// Settles a Run whose one attempt ended with `class`: COMPLETED without
/// one, CANCELLED for a cancel, else FAILED.
pub(crate) const fn settle(class: Option<RunExitClass>) -> Settled {
    let status = match class {
        None => RunStatus::Completed,
        Some(class) => match class.policy() {
            ExitPolicy::EndCancelled => RunStatus::Cancelled,
            ExitPolicy::SalvageTurn
            | ExitPolicy::InfrastructureRetry
            | ExitPolicy::FailNoRetry
            | ExitPolicy::FailIntoFixLoop => RunStatus::Failed,
        },
    };
    Settled {
        status,
        exit_class: class,
        salvaged: false,
    }
}

/// Settles a Run that ended with the cap class `cap` and whose salvage
/// turn ended with `turn`: a report completes it with `salvaged` and the
/// class kept, a cancel cancels it, and anything else fails it with `cap`.
pub(crate) const fn settle_salvage(cap: RunExitClass, turn: Option<RunExitClass>) -> Settled {
    match turn {
        None => Settled {
            status: RunStatus::Completed,
            exit_class: Some(cap),
            salvaged: true,
        },
        Some(RunExitClass::Cancelled) => settle(turn),
        Some(_) => settle(Some(cap)),
    }
}

/// Whether a Run that ended with `class` gets its salvage turn: a cap
/// ending whose provider session the hub may resume.
pub(crate) fn salvages(class: Option<RunExitClass>, resumable: bool) -> bool {
    resumable && class.is_some_and(|class| class.policy() == ExitPolicy::SalvageTurn)
}

/// The login kind `provider`'s Runs of the repository `repo` take now,
/// with the user file `user_config`: what a resume compares the session's
/// login with. `None` when the login is unset or `none`, or the settings
/// cannot be read, so no session resumes on it.
pub(crate) fn current_login(
    user_config: &Path,
    repo: &Repo,
    provider: Provider,
) -> Option<LoginAuth> {
    let logins = dispatch::logins(&dispatch::effective(user_config, repo).ok()?).ok()?;
    match provider {
        Provider::Claude => match logins.claude? {
            ClaudeAuth::Subscription => Some(LoginAuth::Subscription),
            ClaudeAuth::ApiKey => Some(LoginAuth::ApiKey),
            ClaudeAuth::None => None,
        },
        Provider::Codex => logins.codex.map(|auth| match auth {
            CodexAuth::Subscription => LoginAuth::Subscription,
            CodexAuth::ApiKey => LoginAuth::ApiKey,
        }),
    }
}

/// Whether the hub may resume a session whose `hello` named the login
/// `session` while the provider's login is now `current`: a session never
/// resumes across a change of login, as the provider would stop it.
pub(crate) fn resumable(session: AuthSource, current: LoginAuth) -> bool {
    matches!(
        (session, current),
        (AuthSource::Subscription, LoginAuth::Subscription)
            | (AuthSource::ApiKey, LoginAuth::ApiKey)
    )
}

/// What follows a Run that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum After {
    /// Nothing: the Run's ending stands.
    Done,
    /// One retry Run, for the infrastructure ending `class`.
    Retry(RunExitClass),
    /// No retry but a notice, as the retry Run ended on infrastructure too.
    GiveUp {
        /// The Run the retry retried, with its ending.
        first: (RunKey, RunExitClass),
        /// The retry's ending.
        second: RunExitClass,
    },
}

/// Decides what follows a Run that ended with `class` and retried the
/// Run `retried` names with its ending, when it is a retry.
pub(crate) fn after(
    class: Option<RunExitClass>,
    retried: Option<(&RunKey, RunExitClass)>,
) -> After {
    match class {
        Some(class) if class.policy() == ExitPolicy::InfrastructureRetry => match retried {
            None => After::Retry(class),
            Some((run, first)) => After::GiveUp {
                first: (run.clone(), first),
                second: class,
            },
        },
        Some(_) | None => After::Done,
    }
}

/// The message a retry Run that resumes its session goes on with.
pub(crate) fn resume_steer(class: RunExitClass) -> String {
    format!(
        "the previous attempt ended by {}; continue where it stopped",
        name(class)
    )
}

/// The refusal of the tool `tool` during a salvage turn.
pub(crate) fn tools_off(tool: &str) -> Refusal {
    Refusal {
        denied: Denied,
        rule_id: TOOLS_OFF_RULE.to_owned(),
        tier: RefusalTier::Rule,
        reason: format!("the salvage turn runs with tools off, so {tool} is closed"),
        remedy: "end with the AgentReport for the work done so far".to_owned(),
    }
}

/// Writes the QUEUED retry Run of `failed`, bound to `task`, into `state`
/// under the next free Run key and the repository's mutation guard `alone`.
/// The record is filed as a dispatch of the
/// Task under the idempotency key `retry:<failed>`, so a second retry of
/// one Run is refused.
///
/// Returns the retry Run's key.
///
/// # Errors
///
/// Returns why there is no retry: the store's refusal, such as a full writer
/// queue, no Run key left, or a plan that took the Task into a Batch since
/// `failed` ended, as no guard was checked for that Run.
pub(crate) async fn open_retry(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    task: &TaskKey,
    failed: &RunKey,
) -> Result<RunKey, String> {
    let request = RequestStamp::new(
        RETRY_OPERATION,
        &format!("retry:{failed}"),
        &json!({"task": task.as_str(), "retry_of": failed.as_str()}),
    )
    .map_err(|error| error.to_string())?;
    let runs = state
        .load_runs_locked(alone)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(batch) = state.read(|index| dispatch::batch_since(index, task, failed).cloned()) {
        return Err(format!("a plan now holds {task} in {batch}"));
    }
    let retry = state
        .read(|index| next_run(index, runs))
        .map_err(|refusal| format!("{refusal:?}"))?;
    let written: Result<_, StoreError> = state.submit(NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body: Body::EntityCreated(EntityCreated {
            request,
            entity: EntityRow::Run(RunRecord {
                key: retry.clone(),
                binding: RunBinding::Task(task.clone()),
                status: RunStatus::Queued,
                exit_class: None,
                salvaged: false,
                retry_of: Some(failed.clone()),
                interrupted_cause: None,
                worktree_disposition: None,
            }),
        }),
    });
    written
        .map_err(|error| error.to_string())?
        .await
        .map_err(|error| error.to_string())?;
    Ok(retry)
}

/// Files the one notice of `task`'s dispatch failing: its Run `first_run`
/// ended with `first` and the retry `second_run` with `second`. Two
/// out-of-memory kills name the memory cap of `memory_max_bytes`; a retry
/// whose Claude token was refused names the commands that renew it, and a
/// dispatch only when the guards take one.
///
/// # Errors
///
/// Returns why the Task's URN does not form or the store refused the
/// notice.
pub(crate) async fn give_up(
    state: &RepoState,
    task: &TaskKey,
    (first_run, first): &(RunKey, RunExitClass),
    (second_run, second): (&RunKey, RunExitClass),
    memory_max_bytes: u64,
) -> Result<(), String> {
    let project = state.project();
    let subject = Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key: EntityKey::Task(task.clone()),
    })
    .map_err(|error| error.to_string())?;
    let (cause, text) = if *first == RunExitClass::Oom && second == RunExitClass::Oom {
        (
            Cause::OomTwice,
            format!(
                "{task} was killed out of memory twice, in {first_run} and its retry {second_run}; a Run may use {} MiB, so split the Task or free its memory",
                memory_max_bytes >> 20
            ),
        )
    } else {
        let renew = if second == RunExitClass::LoginExpired
            && on_claude_token(state, second_run).await
        {
            let next = state.read(|index| {
                let runs = index.runs_loaded()?;
                match dispatch::guarded(index, runs, project, task) {
                    Ok(()) => Some(", then dispatch the Task again".to_owned()),
                    Err(_) => (task_status(index, task, runs) == Some(TaskStatus::Failed)).then(|| {
                        format!("; {task} is FAILED, and no command of this version moves a FAILED Task")
                    }),
                }
            });
            format!(
                "; make a new token with claude setup-token and save it with eawf setup --claude-token{}",
                next.unwrap_or_default()
            )
        } else {
            String::new()
        };
        (
            Cause::InfrastructureTwice,
            format!(
                "{task} failed twice on infrastructure: {first_run} ended by {} and its retry {second_run} by {}; its dispatch failed{renew}",
                name(*first),
                name(second)
            ),
        )
    };
    notice::file(state, cause, Some(subject), text)
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

/// Whether `run` was last launched on the saved Claude token, as its launch
/// record says. A stream that cannot be read is logged and answers no.
async fn on_claude_token(state: &RepoState, run: &RunKey) -> bool {
    let log = state.repo().runtime_path(RuntimeKind::Log);
    let wanted = run.clone();
    let read = tokio::task::spawn_blocking(move || {
        let mut on_token = false;
        eawf_store::log::replay_runs(&log, |record| {
            if let Payload::Inline(Body::RunLaunch(launch)) = record.payload
                && launch.run == wanted
            {
                on_token = launch.provider == record::Provider::Claude
                    && launch.auth == LoginAuth::Subscription;
            }
        })
        .map(|()| on_token)
        .map_err(|error| error.to_string())
    });
    read.await
        .unwrap_or_else(|error| Err(error.to_string()))
        .unwrap_or_else(|error| {
            tracing::warn!(run = run.as_str(), %error, "the Run's login was not read");
            false
        })
}

/// The wire name of `class`, such as `turn_cap`.
const fn name(class: RunExitClass) -> &'static str {
    match class {
        RunExitClass::NoReport => "no_report",
        RunExitClass::Crash => "crash",
        RunExitClass::Oom => "oom",
        RunExitClass::TurnCap => "turn_cap",
        RunExitClass::BudgetCap => "budget_cap",
        RunExitClass::SchemaRetry => "schema_retry",
        RunExitClass::RateLimited => "rate_limited",
        RunExitClass::LoginExpired => "login_expired",
        RunExitClass::HubRestart => "hub_restart",
        RunExitClass::ProtocolViolation => "protocol_violation",
        RunExitClass::AuthMismatch => "auth_mismatch",
        RunExitClass::Cancelled => "cancelled",
    }
}

/// The root of the cgroup file system.
#[cfg(target_os = "linux")]
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// How long the Run's ending may wait for systemd's word on its scope: a
/// hundred times what it takes on an idle machine.
#[cfg(target_os = "linux")]
const SCOPE_ANSWERS: Duration = Duration::from_secs(2);

/// The program that asks systemd.
#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "systemctl";

/// How often the hub asks systemd whether the scope is settled.
#[cfg(target_os = "linux")]
const SCOPE_POLL: Duration = Duration::from_millis(20);

/// The out-of-memory kills counted in a worker's own cgroup, its Run's
/// scope: the cgroups above it count the kills of every other Run too.
///
/// systemd removes the scope's cgroup within a millisecond or two of its
/// last process, often before the hub reaps the worker. It reads the count
/// first and keeps the scope as failed with the result `oom-kill`, so the
/// hub asks systemd for a count it can no longer read itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OomWatch {
    /// The cgroup's `memory.events`.
    #[cfg(target_os = "linux")]
    events: PathBuf,
    /// Its `oom_kill` count when the watch started.
    #[cfg(target_os = "linux")]
    before: u64,
    /// The unit name of the cgroup's scope; `None` when it is no scope.
    #[cfg(target_os = "linux")]
    scope: Option<String>,
    /// The program that asks systemd about the scope.
    #[cfg(target_os = "linux")]
    systemctl: PathBuf,
}

impl OomWatch {
    /// Starts watching the cgroup of the process `pid`, once it runs in its
    /// scope. Returns `None` off Linux, which reports no out-of-memory kill
    /// here, and where the cgroup or its counts cannot be read.
    #[cfg(target_os = "linux")]
    pub(crate) fn start(pid: u32) -> Option<Self> {
        #[cfg(test)]
        if let Some(watch) = tests::STAND_IN.with_borrow(Clone::clone) {
            return Some(watch);
        }
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        Self::of(Path::new(CGROUP_ROOT), &cgroup)
    }

    /// Starts watching the cgroup that `cgroup`, the text of a process's
    /// `/proc/<pid>/cgroup`, names below the cgroup file system `root`. A
    /// worker killed right after its hello may have lost its scope by now,
    /// which the kernel marks in the text; that scope began with no kill.
    #[cfg(target_os = "linux")]
    fn of(root: &Path, cgroup: &str) -> Option<Self> {
        let path = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        let events = root.join(path).join("memory.events");
        let scope = path
            .rsplit('/')
            .next()
            .filter(|name| name.ends_with(".scope"))
            .map(str::to_owned);
        let before = match std::fs::read_to_string(&events) {
            Ok(text) => oom_kills(&text)?,
            Err(_) if scope.is_some() => 0,
            Err(_) => return None,
        };
        Some(Self {
            events,
            before,
            scope,
            systemctl: SYSTEMCTL.into(),
        })
    }

    /// Off Linux no out-of-memory kill is reported, so there is no watch.
    #[cfg(not(target_os = "linux"))]
    pub(crate) const fn start(_pid: u32) -> Option<Self> {
        None
    }

    /// Returns whether an out-of-memory kill was counted since the start,
    /// for a worker that has exited. After one, the failed scope is cleared
    /// from systemd in the background.
    #[cfg(target_os = "linux")]
    pub(crate) async fn fired(&self) -> bool {
        let fired = match (std::fs::read_to_string(&self.events), &self.scope) {
            (Ok(text), _) => oom_kills(&text).is_some_and(|now| now > self.before),
            (Err(_), Some(scope)) => ended_by_oom(&self.systemctl, scope).await,
            (Err(_), None) => false,
        };
        if fired && let Some(scope) = self.scope.clone() {
            let systemctl = self.systemctl.clone();
            tokio::spawn(async move { clear_failed(&systemctl, &scope).await });
        }
        fired
    }

    /// Off Linux a watch never starts, so it never fires.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn fired(&self) -> std::future::Ready<bool> {
        std::future::ready(false)
    }
}

/// Asks systemd, through the program `systemctl`, whether the user scope
/// `scope`, whose cgroup is gone, ended by an out-of-memory kill. Without
/// that answer within [`SCOPE_ANSWERS`] it did not, and a query that still
/// runs then is killed.
#[cfg(target_os = "linux")]
async fn ended_by_oom(systemctl: &Path, scope: &str) -> bool {
    let answered = async {
        loop {
            if let Some(oom) = ask_systemd(systemctl, scope).await? {
                return Ok::<_, std::io::Error>(oom);
            }
            tokio::time::sleep(SCOPE_POLL).await;
        }
    };
    match tokio::time::timeout(SCOPE_ANSWERS, answered).await {
        Ok(Ok(oom)) => oom,
        Ok(Err(error)) => {
            tracing::warn!(scope, %error, "systemd was not asked about the Run's scope");
            false
        }
        Err(_) => {
            tracing::warn!(
                scope,
                "systemd did not say in time how the Run's scope ended"
            );
            false
        }
    }
}

/// Has systemd, through the program `systemctl`, forget the user scope
/// `scope` once it failed by an out-of-memory kill, as it keeps every failed
/// scope loaded otherwise. The count may be read while the scope still ends,
/// so its result is awaited first. Takes at most twice [`SCOPE_ANSWERS`]; a
/// scope that could not be cleared stays.
#[cfg(target_os = "linux")]
async fn clear_failed(systemctl: &Path, scope: &str) {
    if !ended_by_oom(systemctl, scope).await {
        return;
    }
    let reset = ask(systemctl, &["reset-failed"], scope);
    match tokio::time::timeout(SCOPE_ANSWERS, reset).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::debug!(scope, %error, "the Run's failed scope stays"),
        Err(_) => tracing::debug!(scope, "the Run's failed scope was not cleared in time"),
    }
}

/// Asks once, as [`oom_result`] reads the answer.
///
/// # Errors
///
/// As [`ask`].
#[cfg(target_os = "linux")]
async fn ask_systemd(systemctl: &Path, scope: &str) -> std::io::Result<Option<bool>> {
    let shown = ask(
        systemctl,
        &["show", "-p", "ActiveState", "-p", "Result"],
        scope,
    )
    .await?;
    Ok(oom_result(&shown))
}

/// Runs `verb`, a verb of `systemctl` with its options, on the user scope
/// `scope` alone and returns what it printed. Dropping the future kills it.
///
/// # Errors
///
/// Returns the error of starting `systemctl`, and one naming its status
/// when it failed.
#[cfg(target_os = "linux")]
async fn ask(systemctl: &Path, verb: &[&str], scope: &str) -> std::io::Result<String> {
    let output = tokio::process::Command::from(eawf_layout::process::command(systemctl))
        .arg("--user")
        .args(verb)
        .args(["--", scope])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        let status = output.status;
        return Err(std::io::Error::other(format!("systemctl: {status}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads from `shown`, what `systemctl show` prints of a unit's
/// `ActiveState` and `Result`, whether the unit ended by an out-of-memory
/// kill; `None` while it has not ended.
#[cfg(target_os = "linux")]
fn oom_result(shown: &str) -> Option<bool> {
    let value = |name: &str| {
        shown
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    match value("ActiveState") {
        Some("active" | "activating" | "deactivating") => None,
        Some(_) => Some(value("Result") == Some("oom-kill")),
        None => Some(false),
    }
}

/// Reads the `oom_kill` count of a cgroup's `memory.events` text.
#[cfg(target_os = "linux")]
fn oom_kills(events: &str) -> Option<u64> {
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))
        .and_then(|count| count.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use eawf_model::run::{ExitPolicy, RunExitClass};
    use eawf_model::status::RunStatus;
    use eawf_model::worker::{AuthSource, RefusalTier};
    use eawf_store::record::LoginAuth;
    use serde_json::{Value, json};

    #[cfg(unix)]
    use super::Ended;
    use super::{
        After, Exit, Observed, SALVAGE_MESSAGE, Stop, after, classify, resumable, resume_steer,
        salvages, settle, settle_salvage, tools_off,
    };

    #[cfg(target_os = "linux")]
    thread_local! {
        /// The watch every worker started from this thread gets in place of
        /// one on its real cgroup, which a test cannot make a scope of.
        pub(super) static STAND_IN: std::cell::RefCell<Option<super::OomWatch>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Writes a `systemctl` to `path` that adds its arguments as a line to
    /// the file `asked` and then `does` the rest in the shell.
    #[cfg(target_os = "linux")]
    fn stub_systemctl(
        path: &std::path::Path,
        asked: &std::path::Path,
        does: &str,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n{does}\n", asked.display());
        std::fs::write(path, script)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }

    /// The provider messages of one claude -p fixture.
    fn fixture(text: &str) -> Observed {
        let mut observed = Observed::default();
        for line in text.lines() {
            let payload: Value = serde_json::from_str(line).unwrap_or(Value::Null);
            observed.event(&payload);
        }
        observed
    }

    /// One assistant turn, with `error` when given.
    fn assistant(error: Option<&str>) -> Value {
        let mut payload = json!({
            "type": "assistant",
            "message": {"usage": {"input_tokens": 1000, "output_tokens": 500}},
        });
        if let Some(error) = error {
            payload["error"] = json!(error);
        }
        payload
    }

    /// The observations of `payloads` in order.
    fn observe(payloads: &[Value]) -> Observed {
        let mut observed = Observed::default();
        for payload in payloads {
            observed.event(payload);
        }
        observed
    }

    fn result(subtype: &str) -> Value {
        json!({"type": "result", "subtype": subtype})
    }

    #[test]
    fn each_result_subtype_maps_to_its_class_and_policy() {
        let table = [
            (
                "success",
                RunExitClass::NoReport,
                ExitPolicy::FailIntoFixLoop,
            ),
            (
                "error_during_execution",
                RunExitClass::Crash,
                ExitPolicy::InfrastructureRetry,
            ),
            (
                "error_max_turns",
                RunExitClass::TurnCap,
                ExitPolicy::SalvageTurn,
            ),
            (
                "error_max_budget_usd",
                RunExitClass::BudgetCap,
                ExitPolicy::SalvageTurn,
            ),
            (
                "error_max_structured_output_retries",
                RunExitClass::SchemaRetry,
                ExitPolicy::SalvageTurn,
            ),
        ];
        for (subtype, class, policy) in table {
            // The result decides, whatever the worker's exit status.
            for exit in [Exit::Success, Exit::Failure] {
                let observed = observe(&[assistant(None), result(subtype)]);
                assert_eq!(
                    classify(None, false, &observed, exit),
                    Some(class),
                    "{subtype}"
                );
            }
            assert_eq!(class.policy(), policy, "{subtype}");
        }
        let unknown = observe(&[result("error_from_the_future")]);
        assert_eq!(
            classify(None, false, &unknown, Exit::Success),
            Some(RunExitClass::NoReport)
        );
        assert_eq!(
            classify(None, false, &unknown, Exit::Failure),
            Some(RunExitClass::Crash)
        );
    }

    #[test]
    fn rate_limits_and_refused_logins_override_the_result_subtype() {
        let rejected =
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected"}});
        let allowed = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}});
        let cases = [
            (
                vec![rejected, assistant(None), result("error_during_execution")],
                RunExitClass::RateLimited,
            ),
            (
                vec![
                    assistant(Some("rate_limit")),
                    result("error_during_execution"),
                ],
                RunExitClass::RateLimited,
            ),
            (
                vec![allowed, assistant(None), result("success")],
                RunExitClass::NoReport,
            ),
            (
                vec![
                    assistant(Some("server_error")),
                    result("error_during_execution"),
                ],
                RunExitClass::Crash,
            ),
        ];
        for (payloads, class) in cases {
            let observed = observe(&payloads);
            assert_eq!(
                classify(None, false, &observed, Exit::Success),
                Some(class),
                "{payloads:?}"
            );
        }
        for error in [
            "authentication_failed",
            "oauth_org_not_allowed",
            "account_on_hold",
        ] {
            let observed = observe(&[assistant(Some(error)), result("error_during_execution")]);
            assert_eq!(
                classify(None, false, &observed, Exit::Success),
                Some(RunExitClass::LoginExpired),
                "{error}"
            );
        }
        assert_eq!(
            RunExitClass::RateLimited.policy(),
            ExitPolicy::InfrastructureRetry
        );
        assert_eq!(
            RunExitClass::LoginExpired.policy(),
            ExitPolicy::InfrastructureRetry
        );
    }

    #[test]
    fn recorded_claude_p_streams_classify_by_their_last_result() {
        let c6 = fixture(include_str!(
            "../../tests/fixtures/claude-p/c6-rate-limit-event.jsonl"
        ));
        assert_eq!(
            classify(None, false, &c6, Exit::Success),
            Some(RunExitClass::NoReport),
            "an allowed rate limit event under rate_limit_info refuses nothing"
        );
        let interrupt = fixture(include_str!(
            "../../tests/fixtures/claude-p/interrupt.jsonl"
        ));
        assert_eq!(
            classify(None, false, &interrupt, Exit::Success),
            Some(RunExitClass::Crash)
        );
    }

    #[test]
    fn a_report_stands_unless_the_hub_stopped_the_worker() {
        let observed = observe(&[assistant(None), result("error_max_turns")]);
        assert_eq!(classify(None, true, &observed, Exit::Failure), None);
        assert_eq!(classify(None, true, &observed, Exit::OutOfMemory), None);
        let stops = [
            (
                Stop::ProtocolViolation,
                RunExitClass::ProtocolViolation,
                ExitPolicy::FailNoRetry,
            ),
            (
                Stop::AuthMismatch,
                RunExitClass::AuthMismatch,
                ExitPolicy::FailNoRetry,
            ),
            (
                Stop::TokenCap,
                RunExitClass::BudgetCap,
                ExitPolicy::SalvageTurn,
            ),
            (
                Stop::Cancelled,
                RunExitClass::Cancelled,
                ExitPolicy::EndCancelled,
            ),
        ];
        for (stop, class, policy) in stops {
            assert_eq!(
                classify(Some(stop), true, &observed, Exit::Success),
                Some(class)
            );
            assert_eq!(class.policy(), policy);
        }
    }

    #[test]
    fn an_out_of_memory_kill_or_a_failed_exit_without_a_result_is_infrastructure() {
        let silent = observe(&[assistant(None)]);
        assert_eq!(
            classify(None, false, &silent, Exit::OutOfMemory),
            Some(RunExitClass::Oom)
        );
        assert_eq!(
            classify(None, false, &silent, Exit::Failure),
            Some(RunExitClass::Crash)
        );
        assert_eq!(
            classify(None, false, &silent, Exit::Success),
            Some(RunExitClass::NoReport)
        );
        let capped = observe(&[assistant(None), result("error_max_turns")]);
        assert_eq!(
            classify(None, false, &capped, Exit::OutOfMemory),
            Some(RunExitClass::Oom)
        );
        assert_eq!(RunExitClass::Oom.policy(), ExitPolicy::InfrastructureRetry);
    }

    #[test]
    fn the_token_tally_passes_its_cap_on_the_first_token_over_it() {
        let mut observed = Observed::default();
        assert!(
            !observed.past(Some(0)),
            "an empty tally is not past a cap of 0"
        );
        observed.event(&assistant(None));
        assert!(!observed.past(None), "no cap is never passed");
        assert!(
            !observed.past(Some(1500)),
            "1,500 tokens are not past 1,500"
        );
        assert!(observed.past(Some(1499)));
        observed.event(&result("success"));
        assert!(!observed.past(Some(1500)), "a result adds no tokens");
        observed
            .event(&json!({"type": "assistant", "message": {"usage": {"input_tokens": u64::MAX}}}));
        assert!(observed.past(Some(u64::MAX - 1)), "the tally saturates");
    }

    #[test]
    fn the_token_tally_counts_a_reply_of_many_blocks_once() {
        let block = |id: &str| json!({"type": "assistant", "message": {"id": id, "usage": {"input_tokens": 100}}});
        let observed = observe(&[block("one"), block("two"), block("one"), block("two")]);
        assert!(observed.past(Some(199)));
        assert!(!observed.past(Some(200)), "each reply counts once");
    }

    #[test]
    fn an_infrastructure_ending_retries_once_then_gives_up() {
        let first: eawf_model::keys::RunKey = "RUN-00000001".parse().unwrap();
        for class in [
            RunExitClass::Crash,
            RunExitClass::Oom,
            RunExitClass::RateLimited,
            RunExitClass::LoginExpired,
            RunExitClass::HubRestart,
        ] {
            assert_eq!(after(Some(class), None), After::Retry(class));
            assert_eq!(
                after(Some(RunExitClass::Crash), Some((&first, class))),
                After::GiveUp {
                    first: (first.clone(), class),
                    second: RunExitClass::Crash,
                }
            );
        }
        for class in [
            None,
            Some(RunExitClass::NoReport),
            Some(RunExitClass::TurnCap),
            Some(RunExitClass::BudgetCap),
            Some(RunExitClass::SchemaRetry),
            Some(RunExitClass::ProtocolViolation),
            Some(RunExitClass::AuthMismatch),
            Some(RunExitClass::Cancelled),
        ] {
            assert_eq!(after(class, None), After::Done, "{class:?}");
            assert_eq!(
                after(class, Some((&first, RunExitClass::Crash))),
                After::Done,
                "{class:?}"
            );
        }
    }

    #[test]
    fn a_salvage_report_keeps_the_cap_class_and_anything_else_fails_with_it() {
        for cap in [
            RunExitClass::TurnCap,
            RunExitClass::BudgetCap,
            RunExitClass::SchemaRetry,
        ] {
            let salvaged = settle_salvage(cap, None);
            assert_eq!(salvaged.status, RunStatus::Completed);
            assert_eq!(salvaged.exit_class, Some(cap));
            assert!(salvaged.salvaged);
            for turn in [RunExitClass::NoReport, RunExitClass::Crash, cap] {
                let failed = settle_salvage(cap, Some(turn));
                assert_eq!(failed.status, RunStatus::Failed, "{turn:?}");
                assert_eq!(failed.exit_class, Some(cap), "{turn:?}");
                assert!(!failed.salvaged);
            }
            let cancelled = settle_salvage(cap, Some(RunExitClass::Cancelled));
            assert_eq!(cancelled.status, RunStatus::Cancelled);
            assert_eq!(cancelled.exit_class, Some(RunExitClass::Cancelled));
        }
        assert_eq!(settle(None).status, RunStatus::Completed);
        assert_eq!(settle(Some(RunExitClass::Crash)).status, RunStatus::Failed);
        assert_eq!(
            settle(Some(RunExitClass::Cancelled)).status,
            RunStatus::Cancelled
        );
    }

    #[test]
    fn only_a_cap_ending_with_a_resumable_session_gets_a_salvage_turn() {
        for cap in [
            RunExitClass::TurnCap,
            RunExitClass::BudgetCap,
            RunExitClass::SchemaRetry,
        ] {
            assert!(salvages(Some(cap), true));
            assert!(!salvages(Some(cap), false), "no session to resume");
        }
        for class in [
            None,
            Some(RunExitClass::NoReport),
            Some(RunExitClass::Crash),
        ] {
            assert!(!salvages(class, true), "{class:?}");
        }
    }

    #[test]
    fn a_session_resumes_only_on_the_login_it_reported() {
        assert!(resumable(AuthSource::Subscription, LoginAuth::Subscription));
        assert!(resumable(AuthSource::ApiKey, LoginAuth::ApiKey));
        assert!(!resumable(AuthSource::Subscription, LoginAuth::ApiKey));
        assert!(!resumable(AuthSource::ApiKey, LoginAuth::Subscription));
        assert!(!resumable(AuthSource::ThirdParty, LoginAuth::Subscription));
        assert!(!resumable(AuthSource::ThirdParty, LoginAuth::ApiKey));
    }

    #[test]
    fn the_salvage_turn_refuses_every_tool_and_the_retry_names_the_class() {
        let refusal = tools_off("Bash");
        assert_eq!(refusal.rule_id, "salvage.tools_off");
        assert_eq!(refusal.tier, RefusalTier::Rule);
        assert!(refusal.reason.contains("Bash"), "{}", refusal.reason);
        assert_eq!(
            resume_steer(RunExitClass::RateLimited),
            "the previous attempt ended by rate_limited; continue where it stopped"
        );
        assert!(SALVAGE_MESSAGE.starts_with("Report now."));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn oom_kills_reads_the_count_of_memory_events() {
        let events = "low 0\nhigh 0\nmax 37\noom 1\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(super::oom_kills(events), Some(2));
        assert_eq!(super::oom_kills("oom 1\n"), None, "no oom_kill line");
        assert_eq!(super::oom_kills("oom_kill many\n"), None);
        assert_eq!(super::oom_kills(""), None);
        assert!(
            super::OomWatch::start(u32::MAX).is_none(),
            "no process has the pid"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_exit_status_of_128_plus_a_signal_is_a_signal_death() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::ExitStatus;

        let ended = |raw| Ended::from(ExitStatus::from_raw(raw));
        assert_eq!(ended(9), Ended::Signal, "killed by SIGKILL");
        let cases = [
            (0, Ended::Success),
            (1, Ended::Failure),
            (128, Ended::Failure),
            (129, Ended::Signal),
            (137, Ended::Signal),
            (192, Ended::Signal),
            (193, Ended::Failure),
            (255, Ended::Failure),
        ];
        for (code, expected) in cases {
            assert_eq!(ended(code << 8), expected, "exit status {code}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn oom_class_needs_a_signal_death_and_the_runs_own_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let slice = root.path().join("app.slice");
        let count = |group: &str, kills: u32| {
            let group = slice.join(group);
            std::fs::create_dir_all(&group)?;
            std::fs::write(
                group.join("memory.events"),
                format!("max 9\noom {kills}\noom_kill {kills}\noom_group_kill 0\n"),
            )
        };
        for group in ["", "own.scope", "other.scope"] {
            count(group, 1)?;
        }
        let mut watch =
            super::OomWatch::of(root.path(), "0::/app.slice/own.scope\n").ok_or("no watch")?;
        watch.systemctl = root.path().join("no-systemctl");
        assert!(!watch.fired().await);

        // Another Run's kill counts in its own scope and in the slice.
        count("other.scope", 2)?;
        count("", 2)?;
        let fired = watch.fired().await;
        assert_eq!(Exit::of(Ended::Signal, fired), Exit::Failure);

        count("own.scope", 2)?;
        let fired = watch.fired().await;
        assert_eq!(Exit::of(Ended::Signal, fired), Exit::OutOfMemory);
        assert_eq!(Exit::of(Ended::Failure, fired), Exit::Failure);
        assert_eq!(Exit::of(Ended::Success, fired), Exit::Success);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_scope_gone_before_its_watch_is_still_asked_about() -> Result<(), std::io::Error> {
        let root = tempfile::tempdir()?;
        let watch = |cgroup: &str| super::OomWatch::of(root.path(), cgroup);

        let gone = watch("0::/app.slice/own.scope (deleted)\n");
        assert_eq!(gone.as_ref().map(|gone| gone.before), Some(0));
        let scope = gone.and_then(|gone| gone.scope);
        assert_eq!(scope.as_deref(), Some("own.scope"));

        // systemd is only asked about a scope.
        for cgroup in [
            "0::/app.slice/hub.service\n",
            "0::/\n",
            "1:cpu:/a.scope\n",
            "",
        ] {
            assert_eq!(watch(cgroup), None, "{cgroup:?}");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn oom_class_of_a_scope_that_is_gone_is_read_from_its_systemd_result() {
        let shown = |state: &str, result: &str| {
            super::oom_result(&format!("Result={result}\nActiveState={state}\n"))
        };
        assert_eq!(shown("failed", "oom-kill"), Some(true));
        assert_eq!(shown("failed", "timeout"), Some(false));
        assert_eq!(shown("inactive", "success"), Some(false));
        for state in ["active", "activating", "deactivating"] {
            assert_eq!(shown(state, "oom-kill"), None, "{state}");
        }
        for shown in ["", "Result=oom-kill\n"] {
            assert_eq!(super::oom_result(shown), Some(false), "{shown:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn oom_class_is_failure_without_a_timely_answer_of_systemd()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let asked = dir.path().join("asked");
        let stub = |name: &str, does: &str| -> std::io::Result<std::path::PathBuf> {
            let path = dir.path().join(name);
            stub_systemctl(&path, &asked, does)?;
            Ok(path)
        };
        let killed = "echo ActiveState=failed; echo Result=oom-kill";
        // On the stopped clock no answer is late.
        let still = crate::scheduler::queue::testing::stop_clock();
        let answers = [
            (stub("killed", killed)?, true),
            (
                stub("ended", "echo ActiveState=inactive; echo Result=success")?,
                false,
            ),
            (stub("silent", "")?, false),
            (stub("failing", &format!("{killed}; exit 1"))?, false),
            (dir.path().join("missing"), false),
        ];
        for (systemctl, oom) in answers {
            let fired = super::ended_by_oom(&systemctl, "own.scope").await;
            assert_eq!(fired, oom, "{}", systemctl.display());
            let exit = if oom {
                Exit::OutOfMemory
            } else {
                Exit::Failure
            };
            assert_eq!(Exit::of(Ended::Signal, fired), exit);
        }
        let asked = std::fs::read_to_string(&asked)?;
        assert_eq!(asked.lines().count(), 4, "{asked}");
        for query in asked.lines() {
            assert_eq!(query, "--user show -p ActiveState -p Result -- own.scope");
        }

        // The clock now jumps to the limit while the hub waits.
        drop(still);
        for late in [
            stub("hung", "exec sleep 600")?,
            stub("unsettled", "echo ActiveState=active; echo Result=oom-kill")?,
        ] {
            let waits = tokio::time::Instant::now();
            assert!(!super::ended_by_oom(&late, "own.scope").await);
            let waited = waits.elapsed();
            let limit = std::time::Duration::from_secs(2);
            assert!(waited >= limit, "{}: {waited:?}", late.display());
            assert!(waited < limit + super::SCOPE_POLL, "{waited:?}");
        }
        Ok(())
    }

    /// Waits until `done`, on real time while the clock may stand still;
    /// fails with `what` after a minute, which only a broken hub takes.
    #[cfg(target_os = "linux")]
    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
            tokio::task::yield_now().await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_query_of_systemd_that_is_late_is_killed() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let systemctl = dir.path().join("systemctl");
        let pid = dir.path().join("pid");
        stub_systemctl(
            &systemctl,
            &dir.path().join("asked"),
            &format!("echo $$ > '{}'\nexec sleep 600", pid.display()),
        )?;
        let started = || std::fs::read_to_string(&pid).is_ok_and(|pid| pid.ends_with('\n'));

        // The clock jumps to the limit once the query runs.
        let still = crate::scheduler::queue::testing::stop_clock();
        let runs = async {
            until("the query never started", started).await;
            drop(still);
        };
        let (oom, ()) = tokio::join!(super::ended_by_oom(&systemctl, "own.scope"), runs);

        assert!(!oom);
        let stat = format!("/proc/{}/stat", std::fs::read_to_string(&pid)?.trim());
        // A killed process nobody reaped yet is a zombie.
        let dead = || {
            std::fs::read_to_string(&stat).map_or(true, |stat| {
                stat.rsplit(") ")
                    .next()
                    .is_some_and(|rest| rest.starts_with('Z'))
            })
        };
        until("the late query runs on", dead).await;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_watch_that_fired_clears_the_runs_own_scope() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let asked = dir.path().join("asked");
        let systemctl = dir.path().join("systemctl");
        stub_systemctl(
            &systemctl,
            &asked,
            "echo ActiveState=failed; echo Result=oom-kill",
        )?;
        let events = dir.path().join("memory.events");
        std::fs::write(&events, "oom_kill 1\n")?;
        let mut watch = super::OomWatch {
            events,
            before: 1,
            scope: Some("own.scope".to_owned()),
            systemctl,
        };
        // On the stopped clock no answer is late.
        let _still = crate::scheduler::queue::testing::stop_clock();
        assert!(!watch.fired().await, "no kill since the start");

        watch.before = 0;
        assert!(watch.fired().await);

        let show = "--user show -p ActiveState -p Result -- own.scope\n";
        let cleared = format!("{show}--user reset-failed -- own.scope\n");
        until("the failed scope was not cleared", || {
            std::fs::read_to_string(&asked).is_ok_and(|asked| asked == cleared)
        })
        .await;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn only_the_runs_own_scope_failed_out_of_memory_is_cleared()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let still = crate::scheduler::queue::testing::stop_clock();
        let asks = async |name: &str, state: &str, result: &str, reset: &str| {
            let systemctl = dir.path().join(name);
            let asked = dir.path().join(format!("{name}.asked"));
            let does = format!(
                "case $2 in\nshow) echo ActiveState={state}; echo Result={result} ;;\n*) {reset} ;;\nesac"
            );
            stub_systemctl(&systemctl, &asked, &does)?;
            super::clear_failed(&systemctl, "own.scope").await;
            std::fs::read_to_string(asked)
        };
        let show = "--user show -p ActiveState -p Result -- own.scope\n";
        let cleared = format!("{show}--user reset-failed -- own.scope\n");

        assert_eq!(asks("killed", "failed", "oom-kill", ":").await?, cleared);
        assert_eq!(
            asks("refused", "failed", "oom-kill", "exit 1").await?,
            cleared
        );
        assert_eq!(asks("ended", "inactive", "success", ":").await?, show);
        assert_eq!(asks("timeout", "failed", "timeout", ":").await?, show);

        // Once the hub waits for the reset that hangs, the clock jumps to
        // the limit.
        let waits = tokio::time::Instant::now();
        let hung = async {
            let asked = dir.path().join("hung.asked");
            while !std::fs::read_to_string(&asked).is_ok_and(|asked| asked == cleared) {
                std::thread::sleep(std::time::Duration::from_millis(2));
                tokio::task::yield_now().await;
            }
            drop(still);
        };
        let (asked, ()) = tokio::join!(asks("hung", "failed", "oom-kill", "exec sleep 600"), hung);
        assert_eq!(asked?, cleared);
        let waited = waits.elapsed();
        let limit = super::SCOPE_ANSWERS;
        assert!(
            waited >= limit && waited < limit + super::SCOPE_POLL,
            "{waited:?}"
        );
        Ok(())
    }

    /// Runs the worker through the Runs these tests launch, on Linux where
    /// the jail-off back end runs.
    #[cfg(target_os = "linux")]
    mod runs {
        use std::error::Error;
        use std::fs;
        use std::time::Duration;

        use serde_json::{Value, json};

        use eawf_model::run::RunExitClass;

        use super::super::{OomWatch, give_up};
        use crate::worker::supervise::tests::{
            self as supervised, Fixture, SUBSCRIPTION, TASK, TestResult, fake_worker, scenario,
        };
        use crate::worker::supervise::{Launcher, WorkerProgram};

        /// How long a test waits before it counts the Runs that followed.
        const SETTLE: Duration = Duration::from_millis(500);

        /// A launcher that plays `first` on its first launch and `then` on
        /// every later one: the shell marks the first launch in a file of
        /// `dir`. `then` may pipe the worker's output on with `| ...`.
        fn first_then(
            dir: &std::path::Path,
            first: &str,
            then: &str,
        ) -> Result<Launcher, Box<dyn Error>> {
            let marker = dir.join("launched");
            Ok(Launcher::Program(WorkerProgram {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "if [ -e \"$1\" ]; then \"$0\" {then}; else : > \"$1\"; exec \"$0\" {first}; fi"
                    )
                    .into(),
                    fake_worker()?.into_os_string(),
                    marker.into_os_string(),
                ],
                folders: Vec::new(),
                contract: None,
            }))
        }

        /// The records of `kind`, as their data.
        fn all(fixture: &Fixture, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            Ok(fixture
                .records()?
                .into_iter()
                .filter(|record| record["kind"] == kind)
                .map(|record| record["data"].clone())
                .collect())
        }

        /// The Runs opened, in order.
        fn opened(fixture: &Fixture) -> Result<Vec<Value>, Box<dyn Error>> {
            all(fixture, "run.open")
        }

        /// Waits for the Run that retries `run` and returns its key.
        async fn retry_of(fixture: &Fixture, run: &str) -> Result<String, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(open) = opened(fixture)?
                    .into_iter()
                    .find(|open| open["retry_of"] == run)
                {
                    return open["run"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "the retry names no Run".into());
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("no Run retried {run}").into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// Waits for the first notice filed and returns its data.
        async fn first_notice(fixture: &Fixture) -> Result<Value, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(notice) = all(fixture, "notice")?.into_iter().next() {
                    return Ok(notice);
                }
                if tokio::time::Instant::now() > deadline {
                    return Err("no notice was filed".into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// The hub messages a `sleep` worker piped through `tee` forwarded.
        fn received(seen: &std::path::Path) -> Vec<Value> {
            fs::read_to_string(seen)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|line| line["payload"]["type"] == "fake_worker.received")
                .map(|line| line["payload"]["message"].clone())
                .collect()
        }

        /// Waits until the `sleep` worker teeing into `seen` said hello, and
        /// [`SETTLE`] more.
        async fn greeted(seen: &std::path::Path) -> TestResult {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while !fs::read_to_string(seen).is_ok_and(|text| text.contains("\"hello\"")) {
                if tokio::time::Instant::now() > deadline {
                    return Err("the worker said no hello".into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tokio::time::sleep(SETTLE).await;
            Ok(())
        }

        /// Files the notice of a dispatch whose Run and retry ended with
        /// `classes`, the retry launched on the login of `layer`, its Task in
        /// a Batch with `status` or in none, and returns its text.
        async fn gave_up_text(
            layer: &str,
            classes: (RunExitClass, RunExitClass),
            status: Option<&str>,
        ) -> Result<String, Box<dyn Error>> {
            let fixture = Fixture::with(scenario("report")?, layer, |workers| {
                if layer != SUBSCRIPTION {
                    workers
                        .env
                        .insert("ANTHROPIC_API_KEY".into(), "made-up".into());
                }
            })
            .await?;
            let run = fixture.run().await?;
            fixture.ended(&run).await?;
            if let Some(status) = status {
                let mut task = supervised::planned(TASK, &["src"]);
                task["status"] = json!(status);
                supervised::plan(&fixture, &[task]).await?;
            }
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let first = ("RUN-00000009".parse()?, classes.0);
            give_up(
                &state,
                &TASK.parse()?,
                &first,
                (&run.parse()?, classes.1),
                1 << 30,
            )
            .await?;
            let notice = first_notice(&fixture).await?;
            assert_eq!(notice["code"], "infrastructure_twice", "{notice}");
            Ok(notice["text"].as_str().ok_or("no text")?.to_owned())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_dispatch_that_gives_up_on_an_expired_token_names_the_commands_that_renew_it()
        -> TestResult {
            const API_KEY: &str =
                "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"api_key\"\n"; // pragma: allowlist secret
            let (expired, crash) = (RunExitClass::LoginExpired, RunExitClass::Crash);
            for (layer, classes, named) in [
                (SUBSCRIPTION, (expired, expired), true),
                (SUBSCRIPTION, (crash, expired), true),
                (SUBSCRIPTION, (expired, crash), false),
                (API_KEY, (expired, expired), false),
            ] {
                let text = gave_up_text(layer, classes, None).await?;
                for command in ["claude setup-token", "eawf setup --claude-token"] {
                    assert_eq!(text.contains(command), named, "{classes:?}: {text}");
                }
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_expired_token_advises_only_a_dispatch_that_is_taken() -> TestResult {
            const DISPATCH: &str = ", then dispatch the Task again";
            const FAILED: &str =
                "; ABC-0001 is FAILED, and no command of this version moves a FAILED Task";
            let expired = (RunExitClass::LoginExpired, RunExitClass::LoginExpired);
            for (status, next) in [
                (None, DISPATCH),
                (Some("FAILED"), FAILED),
                (Some("RUNNING"), ""),
            ] {
                let text = gave_up_text(SUBSCRIPTION, expired, status).await?;
                assert!(
                    text.ends_with(&["eawf setup --claude-token", next].concat()),
                    "{status:?}: {text}"
                );
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_second_infrastructure_ending_fails_the_dispatch_with_one_notice() -> TestResult {
            let fixture = Fixture::new(scenario("crash")?, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            assert_eq!(ended["exit_class"], "crash", "{ended}");
            let retry = retry_of(&fixture, &run).await?;
            let open = fixture.of("run.open", &retry)?;
            assert_eq!(
                open[0]["session_ref"], "fake-session",
                "the retry resumes the session the crashed Run recorded"
            );
            assert_eq!(open[0]["task_key"], TASK);
            let again = fixture.ended(&retry).await?;
            assert_eq!(again["status"], "FAILED", "{again}");
            assert_eq!(again["exit_class"], "crash", "{again}");

            let notice = first_notice(&fixture).await?;
            assert_eq!(notice["code"], "infrastructure_twice", "{notice}");
            let text = notice["text"].as_str().unwrap_or_default();
            assert!(text.contains(&run) && text.contains(&retry), "{text}");
            assert!(text.contains("ended by crash"), "{text}");
            assert!(
                notice["subject"]
                    .as_str()
                    .is_some_and(|subject| subject.ends_with(TASK)),
                "{notice}"
            );
            tokio::time::sleep(SETTLE).await;
            assert_eq!(opened(&fixture)?.len(), 2, "one retry and no fix Run");
            assert_eq!(all(&fixture, "notice")?.len(), 1, "one notice");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_retry_that_resumes_got_no_steer_and_is_not_retried() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let seen = dir.join("seen.jsonl");
            let then = format!("sleep | tee '{}'", seen.display());
            let fixture = Fixture::new(first_then(&dir, "crash", &then)?, SUBSCRIPTION).await?;
            let run = fixture.run().await?;
            let retry = retry_of(&fixture, &run).await?;

            greeted(&seen).await?;
            assert!(received(&seen).is_empty(), "{:?}", received(&seen));
            let cancel = fixture
                .control(&retry, json!({"control": "cancel"}), "cancel")
                .await?;
            assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
            tokio::time::sleep(SETTLE).await;
            assert_eq!(opened(&fixture)?.len(), 2, "a cancel is not retried");
            assert!(all(&fixture, "notice")?.is_empty());
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_turn_cap_ending_is_salvaged_by_a_report_and_keeps_its_class() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let fixture =
                Fixture::new(first_then(&dir, "error_max_turns", "report")?, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            assert_eq!(ended["exit_class"], "turn_cap", "{ended}");
            assert_eq!(ended["salvaged"], true, "{ended}");
            let launches = fixture.of("run.launch", &run)?;
            assert_eq!(launches.len(), 2, "{launches:?}");
            assert_eq!(launches[1]["max_turns"], 2, "the turns of a salvage turn");
            tokio::time::sleep(SETTLE).await;
            assert_eq!(opened(&fixture)?.len(), 1, "no retry and no fix Run");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_salvage_turn_without_a_report_fails_the_run_with_its_cap_class() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let launcher = first_then(&dir, "error_max_structured_output_retries", "no_report")?;
            let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "FAILED", "{ended}");
            assert_eq!(ended["exit_class"], "schema_retry", "{ended}");
            assert!(ended.get("salvaged").is_none(), "{ended}");
            assert_eq!(fixture.of("run.launch", &run)?.len(), 2);
            tokio::time::sleep(SETTLE).await;
            assert_eq!(opened(&fixture)?.len(), 1, "no retry and no fix Run");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_salvage_turn_got_no_steer_and_ends_the_run_cancelled() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let seen = dir.join("seen.jsonl");
            let then = format!("sleep | tee '{}'", seen.display());
            let fixture = Fixture::new(
                first_then(&dir, "error_max_budget_usd", &then)?,
                SUBSCRIPTION,
            )
            .await?;
            let run = fixture.run().await?;

            greeted(&seen).await?;
            assert!(received(&seen).is_empty(), "{:?}", received(&seen));
            let cancel = fixture
                .control(&run, json!({"control": "cancel"}), "cancel")
                .await?;
            assert_eq!(cancel["status"], "CANCELLED", "{cancel}");
            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["exit_class"], "cancelled", "{ended}");
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_no_report_or_auth_mismatch_ending_gets_no_retry_and_no_salvage() -> TestResult {
            for name in ["no_report", "wrong_auth", "bad_line"] {
                let fixture = Fixture::new(scenario(name)?, SUBSCRIPTION).await?;
                let run = fixture.run().await?;
                let ended = fixture.ended(&run).await?;
                assert_eq!(ended["status"], "FAILED", "{name}: {ended}");
                tokio::time::sleep(SETTLE).await;
                assert_eq!(opened(&fixture)?.len(), 1, "{name}");
                assert_eq!(fixture.of("run.launch", &run)?.len(), 1, "{name}");
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_token_cap_ends_the_run_as_budget_cap_before_its_salvage_turn() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            // Each turn of `usage` spends 1,500 tokens, so the second
            // passes the cap.
            let layer = format!("{SUBSCRIPTION}[dispatch]\nhelper_max_tokens = 2000\n");
            let fixture = Fixture::new(first_then(&dir, "usage", "report")?, &layer).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["status"], "COMPLETED", "{ended}");
            assert_eq!(ended["exit_class"], "budget_cap", "{ended}");
            assert_eq!(ended["salvaged"], true, "{ended}");
            let errors = fixture.of("run.error", &run)?;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0]["code"], "token_cap_reached");
            let launches = fixture.of("run.launch", &run)?;
            assert_eq!(launches.len(), 2, "{launches:?}");
            assert_eq!(launches[1]["max_turns"], 2);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_change_to_a_login_that_is_not_there_offers_no_salvage_and_cancels_the_retry()
        -> TestResult {
            let other_login = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"api_key\"\n"; // pragma: allowlist secret
            for (first, class) in [("error_max_turns", "turn_cap"), ("crash", "crash")] {
                let root = tempfile::tempdir()?;
                let layer = fs::canonicalize(root.path())?.join("config.toml");
                fs::write(&layer, SUBSCRIPTION)?;
                // The worker changes the login before it ends, as an
                // operator signing in to another account would.
                let launcher = Launcher::Program(WorkerProgram {
                    program: "sh".into(),
                    args: vec![
                        "-c".into(),
                        format!("printf '%s' \"$2\" > \"$1\"; exec \"$0\" {first}").into(),
                        fake_worker()?.into_os_string(),
                        layer.clone().into_os_string(),
                        other_login.into(),
                    ],
                    folders: Vec::new(),
                    contract: None,
                });
                let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
                let user_config = &fixture.hub.workers.user_config;
                fs::remove_file(user_config)?;
                std::os::unix::fs::symlink(&layer, user_config)?;
                let run = fixture.run().await?;
                let ended = fixture.ended(&run).await?;
                assert_eq!(ended["status"], "FAILED", "{first}: {ended}");
                assert_eq!(ended["exit_class"], class, "{first}: {ended}");
                assert_eq!(
                    fixture.of("run.launch", &run)?.len(),
                    1,
                    "{first}: no salvage turn"
                );
                if class == "crash" {
                    let retry = fixture.ended("RUN-00000002").await?;
                    assert_eq!(retry["status"], "CANCELLED", "{retry}");
                    assert_eq!(opened(&fixture)?.len(), 1, "it was never launched");
                }
            }
            Ok(())
        }

        /// Plays a worker killed by a signal whose scope is gone, which the
        /// stand-in for systemd says was killed out of memory.
        #[tokio::test]
        async fn a_killed_worker_whose_gone_scope_ran_out_of_memory_ends_oom() -> TestResult {
            let dir = tempfile::tempdir()?;
            let asked = dir.path().join("asked");
            let systemctl = dir.path().join("systemctl");
            super::stub_systemctl(
                &systemctl,
                &asked,
                "echo ActiveState=failed; echo Result=oom-kill",
            )?;
            super::STAND_IN.set(Some(OomWatch {
                events: dir.path().join("gone").join("memory.events"),
                before: 0,
                scope: Some("own.scope".to_owned()),
                systemctl,
            }));
            let launcher = Launcher::Program(WorkerProgram {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    r#""$0" no_report < /dev/null 2> /dev/null | head -n 1; kill -9 $$"#.into(),
                    fake_worker()?.into_os_string(),
                ],
                folders: Vec::new(),
                contract: None,
            });
            let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;

            assert_eq!(ended["exit_class"], "oom", "{ended}");
            let notice = first_notice(&fixture).await?;
            assert_eq!(notice["code"], "oom_twice", "{notice}");
            let asked = fs::read_to_string(asked)?;
            assert_eq!(
                asked.lines().next(),
                Some("--user show -p ActiveState -p Result -- own.scope")
            );
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "caps a scope's memory through systemd-run --user; run on a host with a user systemd"]
        async fn a_second_out_of_memory_kill_files_the_oom_notice() -> TestResult {
            // The jail-off launch clears the environment, so the user bus
            // systemd-run needs is passed on by name.
            let mut args: Vec<std::ffi::OsString> = Vec::new();
            for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
                if let Some(value) = std::env::var_os(name) {
                    let mut pair = std::ffi::OsString::from(format!("{name}="));
                    pair.push(value);
                    args.push(pair);
                }
            }
            args.extend(
                [
                    "systemd-run",
                    "--user",
                    "--scope",
                    "--quiet",
                    "-p",
                    "MemoryMax=64M",
                    "-p",
                    "MemorySwapMax=0",
                ]
                .map(Into::into),
            );
            let mark = format!("eawf-oom-test-{}", std::process::id());
            args.push(format!("--description={mark}").into());
            args.extend([fake_worker()?.into_os_string(), "oom".into()]);
            let launcher = Launcher::Program(WorkerProgram {
                program: "env".into(),
                args,
                folders: Vec::new(),
                contract: None,
            });
            let fixture = Fixture::new(launcher, SUBSCRIPTION).await?;
            let run = fixture.run().await?;

            let ended = fixture.ended(&run).await?;
            assert_eq!(ended["exit_class"], "oom", "{ended}");
            let retry = retry_of(&fixture, &run).await?;
            let again = fixture.ended(&retry).await?;
            assert_eq!(again["exit_class"], "oom", "{again}");
            let notice = first_notice(&fixture).await?;
            assert_eq!(notice["code"], "oom_twice", "{notice}");
            let text = notice["text"].as_str().unwrap_or_default();
            assert!(text.contains("4096 MiB"), "{text}");

            // Neither scope stays loaded, failed or not.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                let units = tokio::process::Command::new("systemctl")
                    .args(["--user", "list-units", "--all", "--full", "--plain"])
                    .args(["--no-legend", "--type=scope"])
                    .output()
                    .await?;
                assert!(units.status.success(), "{units:?}");
                let units = String::from_utf8(units.stdout)?;
                let loaded: Vec<_> = units.lines().filter(|unit| unit.contains(&mark)).collect();
                if loaded.is_empty() {
                    return Ok(());
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("scopes stay loaded: {loaded:?}").into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}
