//! Classifying a Run's ending, with its one retry or salvage turn.
//!
//! The supervisor feeds each provider message a worker forwards to an
//! [`Observed`]. Once the worker is gone, [`classify`] reads the Run's exit
//! class from it, from the hub's own stop of the worker and from how the
//! process exited. [`after`] then decides what follows: one salvage turn
//! for a cap ending, one retry Run for an infrastructure ending, and a
//! notice in place of a second retry. No model decides any of it.

use std::path::Path;

use eawf_config::model::{ClaudeAuth, CodexAuth, Provider};
use eawf_layout::Repo;
use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::run::{ExitPolicy, RunBinding, RunExitClass, RunRecord};
use eawf_model::status::RunStatus;
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_model::worker::{AuthSource, Denied, Refusal, RefusalTier};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, EntityCreated, EntityRow, LoginAuth, RequestStamp};
use serde_json::{Value, json};

use crate::notice::{self, Cause};
use crate::ops::dispatch::{self, next_run};
use crate::repo_state::RepoState;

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
    /// The input and output tokens of every assistant message so far, the
    /// hub's own tally against the Run's token cap.
    tokens: u64,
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
                let usage = payload
                    .get("message")
                    .and_then(|message| message.get("usage"));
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

/// Why the hub stopped a worker before it ended by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// It wrote a line the protocol does not admit.
    ProtocolViolation,
    /// Its `hello` named another login than the configured one.
    AuthMismatch,
    /// Its tokens passed the Run's token cap.
    TokenCap,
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

/// The steer line a retry Run that resumes its session starts with.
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
/// under the next free Run key. The record is filed as a dispatch of the
/// Task under the idempotency key `retry:<failed>`, so a second retry of
/// one Run is refused.
///
/// Returns the retry Run's key.
///
/// # Errors
///
/// Returns why the key or the record could not be had: the store's
/// refusal, such as a full writer queue, or no Run key left.
pub(crate) async fn open_retry(
    state: &RepoState,
    task: &TaskKey,
    failed: &RunKey,
) -> Result<RunKey, String> {
    let request = RequestStamp::new(
        RETRY_OPERATION,
        &format!("retry:{failed}"),
        &json!({"task": task.as_str(), "retry_of": failed.as_str()}),
    )
    .map_err(|error| error.to_string())?;
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| error.to_string())?;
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
/// out-of-memory kills name the memory cap of `memory_max_bytes`.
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
        (
            Cause::InfrastructureTwice,
            format!(
                "{task} failed twice on infrastructure: {first_run} ended by {} and its retry {second_run} by {}; its dispatch failed",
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

/// The out-of-memory kills counted in the cgroup above a worker's own.
///
/// A Run's transient scope is removed as soon as its last process exits,
/// before the hub reaps the worker, so its own `memory.events` is gone by
/// then; the parent's counts are hierarchical and outlive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OomWatch {
    /// The parent cgroup's `memory.events`.
    #[cfg(target_os = "linux")]
    events: std::path::PathBuf,
    /// Its `oom_kill` count when the watch started.
    #[cfg(target_os = "linux")]
    before: u64,
}

impl OomWatch {
    /// Starts watching the cgroup of the process `pid`, once it runs in its
    /// scope. Returns `None` off Linux, which reports no out-of-memory kill
    /// here, and where the cgroup or its counts cannot be read.
    #[cfg(target_os = "linux")]
    pub(crate) fn start(pid: u32) -> Option<Self> {
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
        let parent = std::path::Path::new(path.trim()).parent()?;
        let events = std::path::Path::new("/sys/fs/cgroup")
            .join(parent.strip_prefix("/").unwrap_or(parent))
            .join("memory.events");
        let before = oom_kills(&std::fs::read_to_string(&events).ok()?)?;
        Some(Self { events, before })
    }

    /// Off Linux no out-of-memory kill is reported, so there is no watch.
    #[cfg(not(target_os = "linux"))]
    pub(crate) const fn start(_pid: u32) -> Option<Self> {
        None
    }

    /// Returns whether an out-of-memory kill was counted since the start.
    #[cfg(target_os = "linux")]
    pub(crate) fn fired(&self) -> bool {
        std::fs::read_to_string(&self.events)
            .ok()
            .and_then(|text| oom_kills(&text))
            .is_some_and(|now| now > self.before)
    }

    /// Off Linux a watch never starts, so it never fires.
    #[cfg(not(target_os = "linux"))]
    pub(crate) const fn fired(&self) -> bool {
        false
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

    use super::{
        After, Exit, Observed, SALVAGE_MESSAGE, Stop, after, classify, resumable, resume_steer,
        salvages, settle, settle_salvage, tools_off,
    };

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

    /// Runs the worker through the Runs these tests launch, on Linux where
    /// the jail-off back end runs.
    #[cfg(target_os = "linux")]
    mod runs {
        use std::error::Error;
        use std::fs;
        use std::time::Duration;

        use serde_json::{Value, json};

        use crate::worker::supervise::tests::{
            Fixture, SUBSCRIPTION, TASK, TestResult, fake_worker, scenario,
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

        /// Waits until the `sleep` worker teeing into `seen` forwarded a
        /// message.
        async fn first_received(seen: &std::path::Path) -> Result<Value, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(message) = received(seen).into_iter().next() {
                    return Ok(message);
                }
                if tokio::time::Instant::now() > deadline {
                    return Err("the worker forwarded no hub message".into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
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
        async fn a_retry_resumes_with_one_steer_line_naming_the_class() -> TestResult {
            let root = tempfile::tempdir()?;
            let dir = fs::canonicalize(root.path())?;
            let seen = dir.join("seen.jsonl");
            let then = format!("sleep | tee '{}'", seen.display());
            let fixture = Fixture::new(first_then(&dir, "crash", &then)?, SUBSCRIPTION).await?;
            let run = fixture.run().await?;
            let retry = retry_of(&fixture, &run).await?;

            assert_eq!(
                first_received(&seen).await?,
                json!({
                    "kind": "steer",
                    "priority": "now",
                    "text": "the previous attempt ended by crash; continue where it stopped",
                })
            );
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
            assert_eq!(launches[1]["max_turns"], 1, "the salvage turn has one turn");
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
        async fn the_salvage_turn_sends_the_report_now_line() -> TestResult {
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

            assert_eq!(
                first_received(&seen).await?,
                json!({"kind": "steer", "priority": "now", "text": super::super::SALVAGE_MESSAGE})
            );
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
            assert_eq!(launches[1]["max_turns"], 1);
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_login_change_starts_the_retry_fresh_and_offers_no_salvage() -> TestResult {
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
                    let retry = retry_of(&fixture, &run).await?;
                    let open = fixture.of("run.open", &retry)?;
                    assert_ne!(
                        open[0]["session_ref"], "fake-session",
                        "the retry starts a fresh session"
                    );
                }
            }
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
            Ok(())
        }
    }
}
