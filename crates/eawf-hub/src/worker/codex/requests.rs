//! The answers to the Codex app-server's own requests, and the mapping of
//! steering and limits onto its methods.
//!
//! The three approval requests are judged as a Claude worker judges a tool
//! call: the call is classed with the worker's table, a call the table
//! keeps inside the Run is accepted at once, and any other is sent to the
//! hub as `guard.judge` and accepted only on `allow`. Under the jail's
//! external sandbox Codex asks rarely, so these answers are a second check
//! point, not the boundary. The other three requests need a tool eawf does
//! not register or an operator a worker cannot reach, so they are refused.

use std::collections::HashMap;
use std::path::PathBuf;

use eawf_model::keys::{Digest, RunKey};
use eawf_model::worker::{GuardJudge, HubAnswer, Judgement, Reply};
use eawf_store::record::{
    self, Body, RateLimit, RateLimitStatus, RequestStamp, Usage, UsageQuality, UsageSource,
    UtcMillis,
};
use serde::Deserialize as _;
use serde_json::{Value, json};

use crate::worker::codex::session::{SessionError, closed};
use crate::worker::codex::types::{
    AccountRateLimitsUpdatedNotification, CommandExecutionApprovalDecision,
    CommandExecutionRequestApprovalParams, CommandExecutionRequestApprovalResponse,
    FileChangeApprovalDecision, FileChangeRequestApprovalParams, FileChangeRequestApprovalResponse,
    GrantedPermissionProfile, JSONRPCRequest, McpServerElicitationAction,
    McpServerElicitationRequestResponse, PermissionGrantScope, PermissionsRequestApprovalParams,
    PermissionsRequestApprovalResponse, RateLimitWindow, RequestId, RequestPermissionProfile,
    ServerNotification, TextUserInput, ThreadTokenUsageUpdatedNotification, TokenUsageBreakdown,
    TurnInterruptParams, TurnSteerParams, UserInput, method,
};
use crate::worker::guard::{Crossing, OUTSIDE_WRITE, UNJUDGED, classify_shell, normal};

/// The JSON-RPC error code of a request the hub does not serve.
const METHOD_NOT_FOUND: i64 = -32601;

/// The JSON-RPC error code of a request the hub refuses to serve.
const REJECTED: i64 = -32000;

/// The lane of a Run's own session, as the supervisor names it.
const MAIN_LANE: &str = "0";

/// What the session does with one app-server request.
#[derive(Debug, PartialEq)]
pub(super) enum Action {
    /// Write this answer to the app-server now.
    Answer(Value),
    /// Send this request to the hub; the app-server's request waits for
    /// the hub's judgement.
    Judge(GuardJudge),
}

/// What an approval request asks for, which shapes its answer.
#[derive(Debug, Clone, PartialEq)]
enum Approval {
    /// A command to run.
    Command,
    /// A patch to apply.
    FileChange,
    /// More permissions for the turn; an accept grants what was asked.
    Permissions(RequestPermissionProfile),
}

impl Approval {
    /// The tool name the hub's judge request carries: the item kind.
    fn tool(&self) -> &'static str {
        match self {
            Self::Command => "commandExecution",
            Self::FileChange => "fileChange",
            Self::Permissions(_) => "permissions",
        }
    }

    /// The app-server's result for this approval: the call accepted when
    /// `accept`, else declined, and the turn goes on either way.
    fn decision(&self, accept: bool) -> Value {
        match self {
            Self::Command => json!(CommandExecutionRequestApprovalResponse {
                decision: if accept {
                    CommandExecutionApprovalDecision::Accept
                } else {
                    CommandExecutionApprovalDecision::Decline
                },
            }),
            Self::FileChange => json!(FileChangeRequestApprovalResponse {
                decision: if accept {
                    FileChangeApprovalDecision::Accept
                } else {
                    FileChangeApprovalDecision::Decline
                },
            }),
            Self::Permissions(asked) if accept => json!(PermissionsRequestApprovalResponse {
                permissions: GrantedPermissionProfile {
                    file_system: asked.file_system.clone(),
                    network: asked.network.clone(),
                },
                scope: Some(PermissionGrantScope::Turn),
                strict_auto_review: None,
            }),
            Self::Permissions(_) => json!(PermissionsRequestApprovalResponse {
                permissions: GrantedPermissionProfile::default(),
                scope: None,
                strict_auto_review: None,
            }),
        }
    }
}

/// An approval request waiting for the hub's judgement.
#[derive(Debug)]
struct Held {
    /// The app-server's id for the request.
    id: RequestId,
    /// What it asks for.
    approval: Approval,
}

/// The app-server requests of one session, and the approval requests that
/// wait for the hub, by the id of their judge request.
#[derive(Debug)]
pub(super) struct Approvals {
    run: RunKey,
    cwd: PathBuf,
    next: u64,
    held: HashMap<u64, Held>,
}

impl Approvals {
    /// Starts the requests of the Run `run`, whose workspace is `cwd`.
    pub(super) fn new(run: RunKey, cwd: PathBuf) -> Self {
        Self {
            run,
            cwd,
            next: 0,
            held: HashMap::new(),
        }
    }

    /// Answers the app-server request `request`, or holds it for the hub's
    /// judgement.
    ///
    /// Returns the answer to write, or the judge request to send to the
    /// hub. A dynamic tool call is also logged as one `protocol_violation`
    /// warning, as eawf registers no dynamic tool.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Protocol`] when the params of an approval
    /// request do not match its closed model.
    pub(super) fn answer(&mut self, request: JSONRPCRequest) -> Result<Action, SessionError> {
        let params = request.params.unwrap_or(Value::Null);
        let (approval, crossing) = match request.method.as_str() {
            method::COMMAND_EXECUTION_REQUEST_APPROVAL => {
                let asked: CommandExecutionRequestApprovalParams = closed(&params)?;
                // An approval that names no command cannot be classed, so it
                // never counts as tier 0.
                let crossing = asked
                    .command
                    .as_deref()
                    .map_or(Some(UNJUDGED), classify_shell);
                (Approval::Command, crossing)
            }
            method::FILE_CHANGE_REQUEST_APPROVAL => {
                let asked: FileChangeRequestApprovalParams = closed(&params)?;
                let outside = asked.grant_root.is_some_and(|root| !self.inside(&root));
                (Approval::FileChange, outside.then_some(OUTSIDE_WRITE))
            }
            method::PERMISSIONS_REQUEST_APPROVAL => {
                let asked: PermissionsRequestApprovalParams = closed(&params)?;
                let crossing = self.permissions(&asked.permissions);
                (Approval::Permissions(asked.permissions), crossing)
            }
            method::TOOL_CALL => {
                tracing::warn!(
                    run = self.run.as_str(),
                    "protocol_violation: Codex called a dynamic tool, and eawf registers none"
                );
                return Ok(Action::Answer(error(
                    &request.id,
                    METHOD_NOT_FOUND,
                    "eawf registers no dynamic tool; its tools are on the Run's MCP server",
                )));
            }
            method::TOOL_REQUEST_USER_INPUT => {
                return Ok(Action::Answer(error(
                    &request.id,
                    REJECTED,
                    "a worker Run cannot reach the operator; end with verdict blocked and a question_set",
                )));
            }
            method::MCP_SERVER_ELICITATION_REQUEST => {
                return Ok(Action::Answer(result(
                    &request.id,
                    &json!(McpServerElicitationRequestResponse {
                        meta: None,
                        action: McpServerElicitationAction::Decline,
                        content: None,
                    }),
                )));
            }
            other => {
                return Ok(Action::Answer(error(
                    &request.id,
                    METHOD_NOT_FOUND,
                    &format!("eawf does not answer {other}"),
                )));
            }
        };
        let Some(crossing) = crossing else {
            return Ok(Action::Answer(result(
                &request.id,
                &approval.decision(true),
            )));
        };
        self.next += 1;
        let judge = GuardJudge {
            id: self.next,
            run: self.run.clone(),
            tool: approval.tool().to_owned(),
            class: crossing.class.to_owned(),
            target_class: crossing.target_class.to_owned(),
            input_digest: digest(&request.method, &params)?,
        };
        self.held.insert(
            self.next,
            Held {
                id: request.id,
                approval,
            },
        );
        Ok(Action::Judge(judge))
    }

    /// Takes the hub's answer `answer` to a judge request.
    ///
    /// Returns the answer to write to the app-server: accept on `allow`,
    /// decline on `deny`. `review` returns none and keeps the request
    /// waiting for the reviewer's decision under the same id; so does an
    /// answer to no held request, or one that is no judgement.
    pub(super) fn judgement(&mut self, answer: HubAnswer) -> Option<Value> {
        let Reply::Judgement(judgement) = answer.reply else {
            return None;
        };
        let accept = match judgement {
            Judgement::Allow { .. } => true,
            Judgement::Deny { .. } => false,
            Judgement::Review { .. } => return None,
        };
        let held = self.held.remove(&answer.answer)?;
        Some(result(&held.id, &held.approval.decision(accept)))
    }

    /// Whether `path`, resolved against the workspace, lies inside it.
    fn inside(&self, path: &str) -> bool {
        normal(&self.cwd.join(path)).starts_with(normal(&self.cwd))
    }

    /// Classes a request for more permissions: a write outside the
    /// workspace crosses, and so does a profile in a form the table cannot
    /// read. Reads and network are tier 0, as the jail and the egress proxy
    /// hold those boundaries themselves.
    fn permissions(&self, asked: &RequestPermissionProfile) -> Option<Crossing> {
        let file_system = asked.file_system.as_ref()?;
        if file_system.entries.is_some() || file_system.glob_scan_max_depth.is_some() {
            return Some(UNJUDGED);
        }
        file_system
            .write
            .iter()
            .flatten()
            .any(|path| !self.inside(path))
            .then_some(OUTSIDE_WRITE)
    }
}

/// The `turn/steer` request that adds `text` to the turn `turn` of the
/// thread `thread`. Both steer priorities map onto it: the session runs one
/// turn, so a message for after it would never be read.
pub(super) fn steer(thread: &str, turn: &str, text: String) -> TurnSteerParams {
    TurnSteerParams {
        thread_id: thread.to_owned(),
        expected_turn_id: turn.to_owned(),
        input: vec![UserInput::Text(Box::new(TextUserInput {
            text,
            text_elements: None,
        }))],
        ..TurnSteerParams::default()
    }
}

/// The `turn/interrupt` request that stops the turn `turn` of the thread
/// `thread`.
pub(super) fn interrupt(thread: &str, turn: &str) -> TurnInterruptParams {
    TurnInterruptParams {
        thread_id: thread.to_owned(),
        turn_id: turn.to_owned(),
    }
}

/// Reads the usage and rate-limit notification `notification` by its
/// closed model, so the rows the supervisor maps from it rest on a checked
/// line; every other notification passes.
///
/// # Errors
///
/// Returns [`SessionError::Protocol`] when a usage or rate-limit
/// notification does not match its model.
pub(super) fn check(notification: &ServerNotification) -> Result<(), SessionError> {
    match notification.method.as_str() {
        method::THREAD_TOKEN_USAGE_UPDATED => {
            closed::<ThreadTokenUsageUpdatedNotification>(&notification.params).map(drop)
        }
        method::ACCOUNT_RATE_LIMITS_UPDATED => {
            closed::<AccountRateLimitsUpdatedNotification>(&notification.params).map(drop)
        }
        _ => Ok(()),
    }
}

/// Maps one app-server message the Codex session of `run` forwarded,
/// `payload`, onto the Run rows it carries; `model` is the model the hello
/// applied.
///
/// Returns one cumulative `usage` row for `thread/tokenUsage/updated`, one
/// `rate_limit` row per window `account/rateLimits/updated` reports, and
/// none for any other message. The session has read both notifications by
/// their closed models, so one that does not parse gives none.
#[must_use]
pub(crate) fn rows(run: &RunKey, model: &str, payload: &Value) -> Vec<Body> {
    let params = payload.get("params").unwrap_or(&Value::Null);
    match payload.get("method").and_then(Value::as_str) {
        Some(method::THREAD_TOKEN_USAGE_UPDATED) => {
            ThreadTokenUsageUpdatedNotification::deserialize(params)
                .map(|updated| vec![Body::Usage(usage(run, model, &updated.token_usage.total))])
                .unwrap_or_default()
        }
        Some(method::ACCOUNT_RATE_LIMITS_UPDATED) => {
            AccountRateLimitsUpdatedNotification::deserialize(params)
                .map(|updated| rate_limits(run, updated))
                .unwrap_or_default()
        }
        Some(_) | None => Vec::new(),
    }
}

/// The cumulative `usage` row of the totals `total`. Codex counts the cached
/// and the cache-written tokens within its input and the reasoning tokens
/// within its output; the row holds each token once, so its kinds add up to
/// the provider's total.
fn usage(run: &RunKey, model: &str, total: &TokenUsageBreakdown) -> Usage {
    let tokens = |count: i64| u64::try_from(count).unwrap_or(0);
    let cache_read = tokens(total.cached_input_tokens);
    let cache_write = tokens(total.cache_write_input_tokens.unwrap_or(0));
    let reasoning = tokens(total.reasoning_output_tokens);
    Usage {
        run: run.clone(),
        lane: MAIN_LANE.to_owned(),
        model: model.to_owned(),
        input_tokens: tokens(total.input_tokens)
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
        output_tokens: tokens(total.output_tokens).saturating_sub(reasoning),
        cache_read_tokens: cache_read,
        cache_write_5m_tokens: 0,
        cache_write_1h_tokens: 0,
        cache_write_unclassed_tokens: cache_write,
        reasoning_tokens: reasoning,
        usage_source: UsageSource::ProviderReceipt,
        is_cumulative: true,
        quality: UsageQuality::Measured,
    }
}

/// One `rate_limit` row per window of `updated`. A set
/// `rateLimitReachedType` marks every window rejected; an update without
/// one names no status, as a rolling update leaves fields out.
fn rate_limits(run: &RunKey, updated: AccountRateLimitsUpdatedNotification) -> Vec<Body> {
    let snapshot = updated.rate_limits;
    let status = snapshot
        .rate_limit_reached_type
        .map(|_| RateLimitStatus::Rejected);
    let row = |window: &str, reading: RateLimitWindow| {
        Body::RateLimit(RateLimit {
            run: run.clone(),
            provider: record::Provider::Codex,
            window: window.to_owned(),
            used_percent: u8::try_from(reading.used_percent.clamp(0, 100)).ok(),
            status,
            resets_at: reading.resets_at.and_then(utc_seconds),
        })
    };
    [
        ("primary", snapshot.primary),
        ("secondary", snapshot.secondary),
    ]
    .into_iter()
    .filter_map(|(window, reading)| reading.map(|reading| row(window, reading)))
    .collect()
}

/// The UTC time of the Unix time `seconds`; none before 1970 or past 9999.
fn utc_seconds(seconds: i64) -> Option<UtcMillis> {
    let seconds = u64::try_from(seconds).ok()?;
    UtcMillis::try_from(eawf_layout::civil::rfc3339_millis(seconds, 0)).ok()
}

/// The digest of an approval request's params, which lets the hub match a
/// repeated request without seeing it.
fn digest(method: &str, params: &Value) -> Result<Digest, SessionError> {
    RequestStamp::new(method, "", params)
        .map(|stamp| stamp.digest)
        .map_err(|error| SessionError::Protocol(error.to_string()))
}

/// The answer to the request `id` with `result`.
fn result(id: &RequestId, result: &Value) -> Value {
    json!({"id": id, "result": result})
}

/// The error answer to the request `id`.
fn error(id: &RequestId, code: i64, message: &str) -> Value {
    json!({"id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use eawf_jail::policy::Profile;
    use eawf_model::worker::{GuardJudge, HubAnswer, HubToWorker, Judgement, Reply, WorkerToHub};
    use eawf_store::record::{Body, LoginAuth, RateLimitStatus};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};

    use super::rows;
    use crate::jail::{judge, review};
    use crate::worker::codex::session::{CodexRun, SessionError, drive};

    /// The app-server's output of one Run, recorded from codex 0.179.0 up
    /// to `thread/start` and shaped by its schema for the turn.
    const TURN_REPORT: &str = include_str!("../../../tests/fixtures/codex/turn-report.jsonl");

    const BUFFER: usize = 1 << 20;
    const RUN: &str = "RUN-00000007";
    const THREAD: &str = "01a29fcf-3cf1-7e71-8b43-b23e396b56ee";
    const TURN: &str = "01a29fd0-12ab-7c3d-9e4f-5a6b7c8d9e0f";

    /// How long one session may take before the test fails instead of
    /// hanging on a request nobody answers.
    const SESSION_WAIT: Duration = Duration::from_secs(20);

    fn run() -> CodexRun {
        CodexRun {
            run: RUN.parse().unwrap(),
            auth: LoginAuth::Subscription,
            model: "gpt-5.5".to_owned(),
            effort: "high".to_owned(),
            cwd: PathBuf::from("worktree"),
            prompt: "Work on Task DEMO-0001.".to_owned(),
            developer_instructions: "Follow the rules.".to_owned(),
        }
    }

    fn fixture() -> Vec<Value> {
        TURN_REPORT
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The fixture with `extra` before its `turn/completed`.
    fn before_completion(extra: Vec<Value>) -> Vec<Value> {
        let mut lines = fixture();
        let at = lines.len() - 1;
        lines.splice(at..at, extra);
        lines
    }

    /// One app-server request of `method` with `params`, under the id
    /// `srv-1`.
    fn request(method: &str, params: Value) -> Value {
        json!({"id": "srv-1", "method": method, "params": params})
    }

    fn command_approval(command: &str) -> Value {
        request(
            "item/commandExecution/requestApproval",
            json!({
                "command": command,
                "cwd": "worktree",
                "itemId": "item-9",
                "startedAtMs": 1797977501000_i64,
                "threadId": THREAD,
                "turnId": TURN,
            }),
        )
    }

    fn file_change_approval(grant_root: Option<&str>) -> Value {
        let mut params = json!({
            "itemId": "item-9",
            "startedAtMs": 1797977501000_i64,
            "threadId": THREAD,
            "turnId": TURN,
        });
        if let Some(root) = grant_root {
            params["grantRoot"] = json!(root);
        }
        request("item/fileChange/requestApproval", params)
    }

    fn permissions_approval(permissions: Value) -> Value {
        request(
            "item/permissions/requestApproval",
            json!({
                "cwd": "worktree",
                "itemId": "item-9",
                "permissions": permissions,
                "startedAtMs": 1797977501000_i64,
                "threadId": THREAD,
                "turnId": TURN,
            }),
        )
    }

    /// Whether the fake app-server may write `line` after `written`, given
    /// the lines the session sent so far: an answer waits for its request,
    /// a `{"wait": METHOD}` marker for a request of that method, and every
    /// line waits until the session has answered each request written
    /// before it.
    fn ready(line: &Value, written: &[Value], received: &[Value]) -> bool {
        let came = |id: &Value, is_request: bool| {
            received.iter().any(|message| {
                message.get("id") == Some(id) && message.get("method").is_some() == is_request
            })
        };
        let answered = written
            .iter()
            .filter(|line| line.get("method").is_some())
            .filter_map(|line| line.get("id"))
            .all(|id| came(id, false));
        let own = if let Some(method) = line.get("wait") {
            received
                .iter()
                .any(|message| message.get("method") == Some(method))
        } else if let (Some(id), None) = (line.get("id"), line.get("method")) {
            came(id, true)
        } else {
            true
        };
        answered && own
    }

    /// Plays the app-server: writes `lines` as [`ready`] lets it, and
    /// returns every line the session wrote once the session closes its
    /// side.
    async fn app_server(server: DuplexStream, lines: Vec<Value>) -> Vec<Value> {
        let (read, mut write) = tokio::io::split(server);
        let mut input = BufReader::new(read).lines();
        let mut received = Vec::new();
        let mut at = 0;
        loop {
            while at < lines.len() && ready(&lines[at], &lines[..at], &received) {
                if lines[at].get("wait").is_none() {
                    write
                        .write_all(format!("{}\n", lines[at]).as_bytes())
                        .await
                        .unwrap();
                }
                at += 1;
            }
            match input.next_line().await {
                Ok(Some(line)) => received.push(serde_json::from_str(&line).unwrap()),
                Ok(None) | Err(_) => return received,
            }
        }
    }

    /// Plays the hub: writes `controls` once the hello comes, answers each
    /// judge request with the judgements `judge` gives for it, in order,
    /// and returns every line the session wrote.
    async fn hub(
        side: DuplexStream,
        judge: impl Fn(&GuardJudge) -> Vec<Judgement>,
        controls: Vec<Value>,
    ) -> Vec<WorkerToHub> {
        let (read, mut write) = tokio::io::split(side);
        let mut lines = BufReader::new(read).lines();
        let mut seen = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let message = WorkerToHub::parse(&line).unwrap();
            let replies: Vec<Value> = match &message {
                WorkerToHub::Hello(_) => controls.clone(),
                WorkerToHub::GuardJudge(request) => judge(request)
                    .into_iter()
                    .map(|judgement| {
                        json!(HubToWorker::Answer(HubAnswer {
                            answer: request.id,
                            reply: Reply::Judgement(judgement),
                        }))
                    })
                    .collect(),
                WorkerToHub::Event(_) | WorkerToHub::ToolCall(_) | WorkerToHub::Report(_) => {
                    Vec::new()
                }
            };
            for reply in replies {
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            seen.push(message);
        }
        seen
    }

    /// What one session against the fake app-server and hub gave.
    struct Played {
        result: Result<(), SessionError>,
        /// The lines the session wrote to the app-server.
        sent: Vec<Value>,
        /// The worker protocol lines the session wrote to the hub.
        hub: Vec<WorkerToHub>,
    }

    impl Played {
        /// The session's answer to the app-server request `srv-1`.
        fn answer(&self) -> &Value {
            let answers: Vec<&Value> = self
                .sent
                .iter()
                .filter(|line| line["id"] == "srv-1")
                .collect();
            assert_eq!(answers.len(), 1, "{:?}", self.sent);
            answers[0]
        }

        /// The judge requests the session sent to the hub.
        fn judged(&self) -> Vec<&GuardJudge> {
            self.hub
                .iter()
                .filter_map(|line| match line {
                    WorkerToHub::GuardJudge(request) => Some(request),
                    WorkerToHub::Hello(_)
                    | WorkerToHub::Event(_)
                    | WorkerToHub::ToolCall(_)
                    | WorkerToHub::Report(_) => None,
                })
                .collect()
        }

        /// The params of the request `method` the session sent.
        fn params(&self, method: &str) -> &Value {
            self.sent
                .iter()
                .find(|line| line["method"] == method)
                .map(|line| &line["params"])
                .unwrap_or_else(|| unreachable!("no {method} in {:?}", self.sent))
        }

        fn reports(&self) -> usize {
            self.hub
                .iter()
                .filter(|line| matches!(line, WorkerToHub::Report(_)))
                .count()
        }
    }

    /// Runs one session against the fake app-server replaying `lines` and
    /// the fake hub judging by `judge` and writing `controls`.
    async fn play(
        lines: Vec<Value>,
        judge: impl Fn(&GuardJudge) -> Vec<Judgement>,
        controls: Vec<Value>,
    ) -> Played {
        let (client, server) = tokio::io::duplex(BUFFER);
        let (codex_out, codex_in) = tokio::io::split(client);
        let (hub_side, session_side) = tokio::io::duplex(BUFFER);
        let run = run();
        let (result, sent, hub) = tokio::time::timeout(SESSION_WAIT, async {
            tokio::join!(
                drive(&run, codex_out, codex_in, session_side),
                app_server(server, lines),
                hub(hub_side, judge, controls)
            )
        })
        .await
        .unwrap();
        Played { result, sent, hub }
    }

    /// The hub's own answers under the default profile, as its judge arm
    /// sends them: the rule's judgement, then the decision of a review.
    fn policy(request: &GuardJudge) -> Vec<Judgement> {
        let answer = judge::answer(request, Profile::Standard);
        let mut judgements = vec![answer.judgement()];
        if let judge::Answer::Review { rule, tier } = answer {
            judgements.push(review::unavailable(request, rule, tier));
        }
        judgements
    }

    fn allow(_: &GuardJudge) -> Vec<Judgement> {
        vec![Judgement::Allow {
            rule_id: "test.allow".to_owned(),
        }]
    }

    fn never(request: &GuardJudge) -> Vec<Judgement> {
        unreachable!("the hub was asked to judge {request:?}")
    }

    #[tokio::test]
    async fn command_approval_inside_the_run_is_accepted_without_asking_the_hub() {
        for command in [
            "/bin/zsh -lc 'cargo test -p demo'",
            "git status",
            "git branch --list",
            "rm -rf target",
        ] {
            let played = play(
                before_completion(vec![command_approval(command)]),
                never,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            assert_eq!(
                played.answer()["result"],
                json!({"decision": "accept"}),
                "{command}"
            );
            assert_eq!(played.reports(), 1, "{command}");
        }
    }

    #[tokio::test]
    async fn command_approval_that_crosses_is_judged_by_the_hub_policy_and_declined() {
        for (command, class, target) in [
            (
                "/bin/zsh -lc 'git push origin main'",
                "git.publish",
                "git_remote",
            ),
            ("cd src && git commit -m done", "git.write", "git_local"),
            (
                "git -C worktree commit --no-verify -m done",
                "guard.hook_bypass",
                "git_local",
            ),
            ("GIT_DIR=x sudo apt install", "proc.privilege", "system"),
            ("docker run demo", "proc.container", "system"),
            ("cargo publish", "git.publish", "registry"),
            ("git branch -D main", "git.write", "git_local"),
        ] {
            let played = play(
                before_completion(vec![command_approval(command)]),
                policy,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            let judged = played.judged();
            assert_eq!(judged.len(), 1, "{command}");
            assert_eq!(judged[0].run.as_str(), RUN);
            assert_eq!(judged[0].tool, "commandExecution");
            assert_eq!(judged[0].class, class, "{command}");
            assert_eq!(judged[0].target_class, target, "{command}");
            assert!(judged[0].input_digest.as_str().starts_with("sha256:"));
            assert_eq!(
                played.answer()["result"],
                json!({"decision": "decline"}),
                "{command}"
            );
            assert_eq!(played.reports(), 1, "{command}");
        }
    }

    #[tokio::test]
    async fn command_approval_without_a_command_is_refused_unjudged() {
        let mut absent = command_approval("");
        absent["params"].as_object_mut().unwrap().remove("command");
        let mut null = absent.clone();
        null["params"]["command"] = Value::Null;
        for approval in [absent, null] {
            let played = play(
                before_completion(vec![approval.clone()]),
                policy,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            let judged = played.judged();
            assert_eq!(judged.len(), 1, "{approval}");
            assert_eq!(judged[0].tool, "commandExecution");
            assert_eq!(judged[0].class, "guard.unjudged");
            assert!(
                matches!(
                    policy(judged[0]).as_slice(),
                    [Judgement::Deny { refusal }] if refusal.rule_id == "guard.unjudged"
                ),
                "the hub refuses the class"
            );
            assert_eq!(
                played.answer()["result"],
                json!({"decision": "decline"}),
                "{approval}"
            );
            assert_eq!(played.reports(), 1, "{approval}");
        }
    }

    #[tokio::test]
    async fn command_approval_that_crosses_is_accepted_when_the_hub_allows() {
        let played = play(
            before_completion(vec![command_approval("git push")]),
            allow,
            Vec::new(),
        )
        .await;
        played.result.as_ref().unwrap();
        assert_eq!(played.answer()["result"], json!({"decision": "accept"}));
    }

    #[tokio::test]
    async fn approval_under_review_waits_for_the_reviewer_decision() {
        for (decision, expected) in [
            (
                Judgement::Allow {
                    rule_id: "review.allow".to_owned(),
                },
                "accept",
            ),
            (policy(&judge_request()).pop().unwrap(), "decline"),
        ] {
            let review = Judgement::Review {
                rule_id: "fs.config_write".to_owned(),
            };
            let played = play(
                before_completion(vec![command_approval("git push")]),
                move |_| vec![review.clone(), decision.clone()],
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            assert_eq!(played.answer()["result"], json!({"decision": expected}));
        }
    }

    fn judge_request() -> GuardJudge {
        GuardJudge {
            id: 1,
            run: RUN.parse().unwrap(),
            tool: "commandExecution".to_owned(),
            class: "git.publish".to_owned(),
            target_class: "git_remote".to_owned(),
            input_digest: format!("sha256:{}", "0".repeat(64)).try_into().unwrap(),
        }
    }

    #[tokio::test]
    async fn file_change_approval_outside_the_workspace_is_judged_and_inside_accepted() {
        for root in [None, Some("src"), Some("src/../tests")] {
            let played = play(
                before_completion(vec![file_change_approval(root)]),
                never,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            assert_eq!(
                played.answer()["result"],
                json!({"decision": "accept"}),
                "{root:?}"
            );
        }
        for (root, judge, expected) in [
            (
                "../elsewhere",
                policy as fn(&GuardJudge) -> Vec<Judgement>,
                "decline",
            ),
            ("src/../../elsewhere", allow, "accept"),
        ] {
            let played = play(
                before_completion(vec![file_change_approval(Some(root))]),
                judge,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            let judged = played.judged();
            assert_eq!(judged.len(), 1, "{root}");
            assert_eq!(judged[0].tool, "fileChange");
            assert_eq!(judged[0].class, "fs.outside_writable");
            assert_eq!(judged[0].target_class, "outside");
            assert_eq!(
                played.answer()["result"],
                json!({"decision": expected}),
                "{root}"
            );
        }
    }

    #[tokio::test]
    async fn permissions_approval_grants_what_was_asked_inside_and_nothing_on_deny() {
        let inside = json!({"fileSystem": {"read": ["../docs"], "write": ["src"]}, "network": {"enabled": true}});
        let played = play(
            before_completion(vec![permissions_approval(inside.clone())]),
            never,
            Vec::new(),
        )
        .await;
        played.result.as_ref().unwrap();
        assert_eq!(
            played.answer()["result"],
            json!({"permissions": inside, "scope": "turn"})
        );

        for (asked, class) in [
            (
                json!({"fileSystem": {"write": ["src", "../elsewhere"]}}),
                "fs.outside_writable",
            ),
            (
                json!({"fileSystem": {"entries": [{"path": "src", "access": "write"}]}}),
                "guard.unjudged",
            ),
        ] {
            let played = play(
                before_completion(vec![permissions_approval(asked.clone())]),
                policy,
                Vec::new(),
            )
            .await;
            played.result.as_ref().unwrap();
            let judged = played.judged();
            assert_eq!(judged.len(), 1, "{asked}");
            assert_eq!(judged[0].tool, "permissions");
            assert_eq!(judged[0].class, class, "{asked}");
            assert_eq!(
                played.answer()["result"],
                json!({"permissions": {}}),
                "{asked}"
            );
        }
    }

    #[tokio::test]
    async fn approval_outside_its_schema_ends_the_session() {
        let mut approval = command_approval("git push");
        approval["params"].as_object_mut().unwrap().remove("itemId");
        let played = play(before_completion(vec![approval]), never, Vec::new()).await;
        assert!(
            matches!(played.result, Err(SessionError::Protocol(_))),
            "{:?}",
            played.result
        );
        assert_eq!(played.reports(), 0);
    }

    /// A writer the test reads back, for the hub's log.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test]
    async fn dynamic_tool_call_gets_an_error_and_one_protocol_violation_warning() {
        let log = Log::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish();
        let _logging = tracing::subscriber::set_default(subscriber);
        let call = request(
            "item/tool/call",
            json!({"tool": "lookup", "arguments": {}, "callId": "c1", "threadId": THREAD, "turnId": TURN}),
        );
        let played = play(before_completion(vec![call]), never, Vec::new()).await;
        played.result.as_ref().unwrap();
        let answer = played.answer();
        assert_eq!(answer["error"]["code"], -32601);
        assert!(answer.get("result").is_none());
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let warnings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("protocol_violation"))
            .collect();
        assert_eq!(warnings.len(), 1, "{text}");
        assert!(warnings[0].contains("WARN"), "{text}");
        assert!(warnings[0].contains(RUN), "{text}");
    }

    #[tokio::test]
    async fn user_input_request_is_rejected() {
        let ask = request(
            "item/tool/requestUserInput",
            json!({"itemId": "item-9", "questions": [], "threadId": THREAD, "turnId": TURN}),
        );
        let played = play(before_completion(vec![ask]), never, Vec::new()).await;
        played.result.as_ref().unwrap();
        let answer = played.answer();
        assert_eq!(answer["error"]["code"], -32000);
        assert!(answer.get("result").is_none());
        assert!(played.judged().is_empty());
    }

    #[tokio::test]
    async fn mcp_elicitation_is_declined() {
        let ask = request(
            "mcpServer/elicitation/request",
            json!({"serverName": "eawf", "message": "Pick one.", "threadId": THREAD, "turnId": TURN}),
        );
        let played = play(before_completion(vec![ask]), never, Vec::new()).await;
        played.result.as_ref().unwrap();
        assert_eq!(played.answer()["result"], json!({"action": "decline"}));
    }

    #[tokio::test]
    async fn steer_becomes_turn_steer_on_the_running_turn() {
        for priority in ["next", "now"] {
            let played = play(
                before_completion(vec![
                    json!({"wait": "turn/steer"}),
                    json!({"id": 5, "result": {"turnId": TURN}}),
                ]),
                never,
                vec![json!({"kind": "steer", "priority": priority, "text": "Run the tests."})],
            )
            .await;
            played.result.as_ref().unwrap();
            assert_eq!(
                *played.params("turn/steer"),
                json!({
                    "threadId": THREAD,
                    "expectedTurnId": TURN,
                    "input": [{"type": "text", "text": "Run the tests."}],
                }),
                "{priority}"
            );
            assert_eq!(played.reports(), 1, "{priority}");
        }
    }

    #[tokio::test]
    async fn interrupt_becomes_turn_interrupt_on_the_running_turn() {
        let mut lines = fixture();
        let completed = lines.last_mut().unwrap();
        completed["params"]["turn"]["status"] = json!("interrupted");
        let at = lines.len() - 1;
        lines.splice(
            at..at,
            [
                json!({"wait": "turn/interrupt"}),
                json!({"id": 5, "result": {}}),
            ],
        );
        let played = play(lines, never, vec![json!({"kind": "interrupt"})]).await;
        assert!(
            matches!(
                played.result,
                Err(SessionError::TurnEnded {
                    status: "interrupted",
                    ..
                })
            ),
            "{:?}",
            played.result
        );
        assert_eq!(
            *played.params("turn/interrupt"),
            json!({"threadId": THREAD, "turnId": TURN})
        );
    }

    /// A rate-limit update with the windows `primary` and `secondary` and
    /// the reached type `reached`.
    fn rate_limits(primary: Value, secondary: Value, reached: Value) -> Value {
        json!({
            "method": "account/rateLimits/updated",
            "params": {"rateLimits": {
                "limitId": "codex",
                "primary": primary,
                "secondary": secondary,
                "rateLimitReachedType": reached,
            }},
            "emittedAtMs": 1797977520000_i64,
        })
    }

    fn token_usage() -> Value {
        fixture()
            .into_iter()
            .find(|line| line["method"] == "thread/tokenUsage/updated")
            .unwrap()
    }

    #[test]
    fn token_usage_maps_to_one_cumulative_usage_row() {
        let run = RUN.parse().unwrap();
        let mut payload = token_usage();
        payload["params"]["tokenUsage"]["total"]["cacheWriteInputTokens"] = json!(64);
        let rows = rows(&run, "gpt-5.5", &payload);
        assert_eq!(rows.len(), 1);
        let Body::Usage(usage) = &rows[0] else {
            unreachable!("not a usage row: {rows:?}")
        };
        assert_eq!(
            serde_json::to_value(usage).unwrap(),
            json!({
                "run": RUN,
                "lane": "0",
                "model": "gpt-5.5",
                "input_tokens": 2754,
                "output_tokens": 556,
                "cache_read_tokens": 9216,
                "cache_write_5m_tokens": 0,
                "cache_write_1h_tokens": 0,
                "cache_write_unclassed_tokens": 64,
                "reasoning_tokens": 256,
                "usage_source": "provider_receipt",
                "is_cumulative": true,
                "quality": "measured",
            })
        );
        let total = usage.input_tokens
            + usage.output_tokens
            + usage.cache_read_tokens
            + usage.cache_write_unclassed_tokens
            + usage.reasoning_tokens;
        assert_eq!(total, 12846, "the provider's own total");
    }

    #[test]
    fn token_usage_with_parts_over_their_whole_counts_no_negative_rest() {
        let mut payload = token_usage();
        let total = &mut payload["params"]["tokenUsage"]["total"];
        total["cachedInputTokens"] = json!(12035);
        total["reasoningOutputTokens"] = json!(813);
        let rows = rows_of(&payload);
        let [Body::Usage(usage)] = rows.as_slice() else {
            unreachable!("not one usage row: {rows:?}")
        };
        assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
    }

    #[test]
    fn rate_limits_map_to_one_row_per_window() {
        let run = RUN.parse().unwrap();
        let payload = rate_limits(
            json!({"usedPercent": 42, "resetsAt": 1797980000_i64, "windowDurationMins": 300}),
            json!({"usedPercent": 7, "resetsAt": null}),
            Value::Null,
        );
        let rows: Vec<Value> = rows(&run, "gpt-5.5", &payload)
            .iter()
            .map(|row| {
                let Body::RateLimit(limit) = row else {
                    unreachable!("not a rate_limit row: {row:?}")
                };
                serde_json::to_value(limit).unwrap()
            })
            .collect();
        assert_eq!(
            rows,
            [
                json!({"run": RUN, "provider": "codex", "window": "primary", "used_percent": 42, "status": null, "resets_at": "2026-12-22T22:53:20.000Z"}),
                json!({"run": RUN, "provider": "codex", "window": "secondary", "used_percent": 7, "status": null, "resets_at": null}),
            ]
        );
    }

    #[test]
    fn rate_limit_reached_marks_each_window_rejected_and_bounds_its_readings() {
        let run = RUN.parse().unwrap();
        let payload = rate_limits(
            json!({"usedPercent": 130, "resetsAt": -5}),
            Value::Null,
            json!("rate_limit_reached"),
        );
        let rows = rows(&run, "gpt-5.5", &payload);
        assert_eq!(rows.len(), 1);
        let Body::RateLimit(limit) = &rows[0] else {
            unreachable!("not a rate_limit row: {rows:?}")
        };
        assert_eq!(limit.status, Some(RateLimitStatus::Rejected));
        assert_eq!(limit.used_percent, Some(100));
        assert_eq!(limit.resets_at, None);
        let empty = rate_limits(Value::Null, Value::Null, Value::Null);
        assert!(rows_of(&empty).is_empty());
    }

    fn rows_of(payload: &Value) -> Vec<Body> {
        rows(&RUN.parse().unwrap(), "gpt-5.5", payload)
    }

    #[test]
    fn other_messages_give_no_rows() {
        for payload in fixture()
            .into_iter()
            .filter(|line| line["method"] != "thread/tokenUsage/updated")
        {
            assert!(rows_of(&payload).is_empty(), "{payload}");
        }
        assert!(rows_of(&json!({})).is_empty());
    }

    #[tokio::test]
    async fn limits_notification_outside_its_schema_ends_the_session() {
        let mut usage = token_usage();
        usage["params"]["tokenUsage"]["total"]["unknownTokens"] = json!(1);
        let limits = rate_limits(json!({"usedPercent": "high"}), Value::Null, Value::Null);
        for bad in [usage, limits] {
            let lines = fixture()
                .into_iter()
                .filter(|line| line["method"] != "thread/tokenUsage/updated")
                .collect::<Vec<_>>();
            let at = lines.len() - 1;
            let mut lines = lines;
            lines.insert(at, bad.clone());
            let played = play(lines, never, Vec::new()).await;
            assert!(
                matches!(played.result, Err(SessionError::Protocol(_))),
                "{bad}: {:?}",
                played.result
            );
            assert_eq!(played.reports(), 0, "{bad}");
        }
    }

    /// A hub whose Codex worker plays `lines`, with `inflight_tokens` as the
    /// budget, and the file the worker reads them from.
    #[cfg(target_os = "linux")]
    async fn supervised(
        lines: &[Value],
        inflight_tokens: u64,
    ) -> Result<
        (
            crate::worker::supervise::tests::Fixture,
            tempfile::NamedTempFile,
        ),
        Box<dyn std::error::Error>,
    > {
        use std::fs;

        use crate::worker::codex::session::tests::FAKE_APP_SERVER;
        use crate::worker::supervise::tests::Fixture;
        use crate::worker::supervise::{Launcher, WorkerProgram};

        let transcript = tempfile::NamedTempFile::new()?;
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(transcript.path(), text)?;
        let launcher = Launcher::Program(WorkerProgram {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                FAKE_APP_SERVER.into(),
                "sh".into(),
                transcript.path().as_os_str().to_owned(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let user_layer = format!(
            "schema_version = \"2.0\"\n[accounts.codex]\nauth = \"subscription\"\n[budget]\ninflight_tokens = {inflight_tokens}\n"
        );
        let fixture = Fixture::with(launcher, &user_layer, |workers| {
            workers.certified = vec![eawf_config::model::Provider::Codex];
            let store = workers.operator_home.join(".codex");
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("auth.json"), "{}").unwrap();
        })
        .await?;
        Ok((fixture, transcript))
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn budget_counts_the_total_the_provider_reports() -> Result<(), Box<dyn std::error::Error>>
    {
        // The turn never completes, so only the budget ends the Run.
        let lines: Vec<Value> = fixture()
            .into_iter()
            .filter(|line| line["method"] != "turn/completed")
            .collect();
        let (hub, _transcript) = supervised(&lines, 12845).await?;
        let run = hub.run().await?;
        let ended = hub.ended(&run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        let crossings = hub.of("budget.crossing", &run)?;
        assert_eq!(crossings[0]["spent"], 12846, "{crossings:?}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_and_rate_limit_rows_are_recorded_under_the_supervisor()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = before_completion(vec![rate_limits(
            json!({"usedPercent": 42, "resetsAt": 1797980000_i64}),
            json!({"usedPercent": 7}),
            Value::Null,
        )]);
        // The budget is the turn's own total, which does not pass it.
        let (fixture, _transcript) = supervised(&lines, 12846).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert!(fixture.of("budget.crossing", &run)?.is_empty());
        let usage = fixture.of("usage", &run)?;
        assert_eq!(usage.len(), 1, "{usage:?}");
        assert_eq!(usage[0]["model"], "gpt-5.5");
        assert_eq!(usage[0]["input_tokens"], 2818);
        assert_eq!(usage[0]["cache_read_tokens"], 9216);
        assert_eq!(usage[0]["is_cumulative"], true);
        let limits = fixture.of("rate_limit", &run)?;
        let windows: Vec<&Value> = limits.iter().map(|row| &row["window"]).collect();
        assert_eq!(windows, ["primary", "secondary"], "{limits:?}");
        assert_eq!(limits[0]["provider"], "codex");
        assert_eq!(limits[0]["used_percent"], 42);
        Ok(())
    }
}
