//! A scripted worker for the hub's runtime tests: it speaks the worker
//! protocol over standard input and output and plays one named scenario,
//! so no test needs a provider login.
//!
//! Usage: `fake-worker <scenario>`.
//!
//! Every scenario but `wrong_auth`, `no_login` and `no_login_report` opens
//! with a `hello` naming a plan login, then forwards a provider `system` `init` message as an `event`.
//! The provider messages it forwards have the Agent SDK's shapes; each
//! assistant turn uses 1000 input and 500 output tokens.
//!
//! | Scenario | What follows the opening |
//! | --- | --- |
//! | `report` | one assistant turn, a `success` result carrying the report as its structured output, and the `report` |
//! | `no_report` | one assistant turn and a `success` result; no report |
//! | `bad_line` | one line of an unknown kind, which the protocol refuses |
//! | `wrong_auth` | as `report`, after a `hello` naming a third-party login |
//! | `error_during_execution`, `error_max_turns`, `error_max_budget_usd`, `error_max_structured_output_retries` | one assistant turn and a result of that subtype |
//! | `rate_limit` | a `rejected` rate limit event resetting a minute from now, an assistant error `rate_limit` and an `error_during_execution` result |
//! | `auth_failure` | an assistant error `authentication_failed` and an `error_during_execution` result |
//! | `no_login` | as `auth_failure`, after a `hello` naming no login |
//! | `no_login_report` | as `report`, after a `hello` naming no login |
//! | `crash` | one assistant turn, then exit status 3 |
//! | `oom` | one assistant turn, then it writes to 256 MiB of memory, which a smaller memory cap kills out of memory; uncapped, exit status 4 |
//! | `sleep` | one `event` per hub message read, holding it under `message`, until a `cancel` or the end of input |
//! | `usage` | three assistant turns, a `success` result with their summed usage, and the `report` |
//!
//! Every line written is flushed at once, so a reader sees it while the
//! worker runs. The hub messages `sleep` reads are not answered.
//!
//! Exit status: 0 when the scenario ends as scripted; 3 for `crash`; 4
//! for an `oom` no memory cap killed; 1
//! when standard output cannot be written or `sleep` reads a line that is
//! no hub message; 2 on a bad command line, printing the usage and the
//! scenario names to standard error.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_model::keys::CriterionKey;
use eawf_model::seal::Outcome;
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, CriterionReport, Hello, HubControl, HubToWorker,
    ReportMessage, Verdict, WorkerEvent, WorkerToHub,
};
use serde_json::{Value, json};

/// The provider session every forwarded message names.
const SESSION: &str = "fake-session";

/// The model the worker claims to apply.
const MODEL: &str = "fake-model";

/// The input tokens of one assistant turn.
const TURN_INPUT_TOKENS: u64 = 1000;

/// The output tokens of one assistant turn.
const TURN_OUTPUT_TOKENS: u64 = 500;

/// How long after now the rejected rate limit resets.
const RATE_LIMIT_RESET: Duration = Duration::from_secs(60);

/// The exit status of `crash`.
const CRASH_STATUS: u8 = 3;

/// The exit status of an `oom` no memory cap killed.
const UNCAPPED_STATUS: u8 = 4;

/// The memory `oom` writes to: enough to pass a test's small cap, little
/// enough to be harmless uncapped.
const OOM_BYTES: usize = 256 << 20;

/// The size of one page `oom` writes to, so each page is backed.
const PAGE_BYTES: usize = 4096;

/// A scripted ending.
#[derive(Debug, Clone, Copy)]
enum Scenario {
    Report,
    NoReport,
    BadLine,
    WrongAuth,
    ErrorDuringExecution,
    ErrorMaxTurns,
    ErrorMaxBudgetUsd,
    ErrorMaxStructuredOutputRetries,
    RateLimit,
    AuthFailure,
    NoLogin,
    NoLoginReport,
    Crash,
    Oom,
    Sleep,
    Usage,
}

/// Each scenario by the name the command line gives it.
const SCENARIOS: [(&str, Scenario); 16] = [
    ("report", Scenario::Report),
    ("no_report", Scenario::NoReport),
    ("bad_line", Scenario::BadLine),
    ("wrong_auth", Scenario::WrongAuth),
    ("error_during_execution", Scenario::ErrorDuringExecution),
    ("error_max_turns", Scenario::ErrorMaxTurns),
    ("error_max_budget_usd", Scenario::ErrorMaxBudgetUsd),
    (
        "error_max_structured_output_retries",
        Scenario::ErrorMaxStructuredOutputRetries,
    ),
    ("rate_limit", Scenario::RateLimit),
    ("auth_failure", Scenario::AuthFailure),
    ("no_login", Scenario::NoLogin),
    ("no_login_report", Scenario::NoLoginReport),
    ("crash", Scenario::Crash),
    ("oom", Scenario::Oom),
    ("sleep", Scenario::Sleep),
    ("usage", Scenario::Usage),
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let scenario = match args.as_slice() {
        [name] => SCENARIOS
            .iter()
            .find(|(known, _)| known == name)
            .map(|&(_, scenario)| scenario),
        _ => None,
    };
    let Some(scenario) = scenario else {
        let names: Vec<&str> = SCENARIOS.iter().map(|&(name, _)| name).collect();
        eprintln!("usage: fake-worker <scenario>");
        eprintln!("scenarios: {}", names.join(" "));
        return ExitCode::from(2);
    };
    let mut worker = Worker {
        out: io::stdout().lock(),
        sent: 0,
    };
    match play(scenario, &mut worker) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("fake-worker: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Plays `scenario` and returns the exit status it ends with.
///
/// # Errors
///
/// Returns the error of writing a line, and `InvalidData` when `sleep`
/// reads a line that is no hub message.
fn play(scenario: Scenario, worker: &mut Worker<impl Write>) -> io::Result<ExitCode> {
    let auth = match scenario {
        Scenario::WrongAuth => AuthSource::ThirdParty,
        Scenario::NoLogin | Scenario::NoLoginReport => AuthSource::None,
        Scenario::Report
        | Scenario::NoReport
        | Scenario::BadLine
        | Scenario::ErrorDuringExecution
        | Scenario::ErrorMaxTurns
        | Scenario::ErrorMaxBudgetUsd
        | Scenario::ErrorMaxStructuredOutputRetries
        | Scenario::RateLimit
        | Scenario::AuthFailure
        | Scenario::Crash
        | Scenario::Oom
        | Scenario::Sleep
        | Scenario::Usage => AuthSource::Subscription,
    };
    worker.hello(auth)?;
    worker.init()?;
    match scenario {
        Scenario::Report | Scenario::WrongAuth | Scenario::NoLoginReport => worker.finish(1)?,
        Scenario::Usage => worker.finish(3)?,
        Scenario::NoReport => {
            worker.assistant(None)?;
            worker.result("success", 1, None)?;
        }
        Scenario::BadLine => worker.line(r#"{"kind":"shout","text":"no such message"}"#)?,
        Scenario::ErrorDuringExecution => worker.fail_turn("error_during_execution")?,
        Scenario::ErrorMaxTurns => worker.fail_turn("error_max_turns")?,
        Scenario::ErrorMaxBudgetUsd => worker.fail_turn("error_max_budget_usd")?,
        Scenario::ErrorMaxStructuredOutputRetries => {
            worker.fail_turn("error_max_structured_output_retries")?;
        }
        Scenario::RateLimit => {
            worker.rate_limit_rejected()?;
            worker.assistant(Some("rate_limit"))?;
            worker.result("error_during_execution", 1, None)?;
        }
        Scenario::AuthFailure | Scenario::NoLogin => {
            worker.assistant(Some("authentication_failed"))?;
            worker.result("error_during_execution", 1, None)?;
        }
        Scenario::Crash => {
            worker.assistant(None)?;
            return Ok(ExitCode::from(CRASH_STATUS));
        }
        Scenario::Oom => {
            worker.assistant(None)?;
            fill_memory();
            return Ok(ExitCode::from(UNCAPPED_STATUS));
        }
        Scenario::Sleep => worker.echo_until_cancel(io::stdin().lock())?,
    }
    Ok(ExitCode::SUCCESS)
}

/// The writing end of the protocol.
struct Worker<W> {
    /// Where the lines go.
    out: W,
    /// The provider messages forwarded so far, which numbers their ids.
    sent: u64,
}

impl<W: Write> Worker<W> {
    /// Writes `message` as one line.
    fn send(&mut self, message: &WorkerToHub) -> io::Result<()> {
        serde_json::to_writer(&mut self.out, message)?;
        self.out.write_all(b"\n")?;
        self.out.flush()
    }

    /// Writes `line` as it is, for a line the protocol does not admit.
    fn line(&mut self, line: &str) -> io::Result<()> {
        writeln!(self.out, "{line}")?;
        self.out.flush()
    }

    /// Writes the `hello` naming the login `auth`.
    fn hello(&mut self, auth: AuthSource) -> io::Result<()> {
        self.send(&WorkerToHub::Hello(Hello {
            protocol: "1.0".to_owned(),
            effort_applied: "high".to_owned(),
            model_applied: MODEL.to_owned(),
            sdk_version: Some("0.0.0".to_owned()),
            cli_version: "0.0.0".to_owned(),
            auth_source: auth,
            cache_ttl: CacheTtl::FiveMinutes,
        }))
    }

    /// Forwards one provider message, giving it the next message id.
    fn event(&mut self, mut payload: Value) -> io::Result<()> {
        self.sent += 1;
        payload["uuid"] = json!(format!("00000000-0000-4000-8000-{:012}", self.sent));
        payload["session_id"] = json!(SESSION);
        self.send(&WorkerToHub::Event(WorkerEvent { payload }))
    }

    /// Forwards the provider's session start.
    fn init(&mut self) -> io::Result<()> {
        self.event(json!({"type": "system", "subtype": "init", "model": MODEL}))
    }

    /// Forwards one assistant turn, carrying `error` when given.
    fn assistant(&mut self, error: Option<&str>) -> io::Result<()> {
        let mut payload = json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {
                "type": "message",
                "role": "assistant",
                "model": MODEL,
                "content": [{"type": "text", "text": "The fake worker works."}],
                "stop_reason": "end_turn",
                "usage": usage(1),
            },
        });
        if let Some(error) = error {
            payload["error"] = json!(error);
        }
        self.event(payload)
    }

    /// Forwards the result of `subtype` after `turns` assistant turns,
    /// carrying `structured_output` on a `success` result when given.
    fn result(
        &mut self,
        subtype: &str,
        turns: u64,
        structured_output: Option<Value>,
    ) -> io::Result<()> {
        let mut payload = json!({
            "type": "result",
            "subtype": subtype,
            "is_error": subtype != "success",
            "num_turns": turns,
            "duration_ms": 10 * turns,
            "duration_api_ms": 10 * turns,
            "stop_reason": "end_turn",
            "total_cost_usd": 0.0,
            "usage": usage(turns),
            "modelUsage": {},
            "permission_denials": [],
        });
        if subtype == "success" {
            payload["result"] = json!("done");
            if let Some(output) = structured_output {
                payload["structured_output"] = output;
            }
        } else {
            payload["errors"] = json!([format!("the fake worker ended with {subtype}")]);
        }
        self.event(payload)
    }

    /// Forwards a rate limit event rejecting the turn.
    fn rate_limit_rejected(&mut self) -> io::Result<()> {
        let resets_at = (SystemTime::now() + RATE_LIMIT_RESET)
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        self.event(json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "rejected", "resetsAt": resets_at},
        }))
    }

    /// Plays `turns` assistant turns, a `success` result and the report.
    fn finish(&mut self, turns: u64) -> io::Result<()> {
        for _ in 0..turns {
            self.assistant(None)?;
        }
        let report = report()?;
        self.result("success", turns, Some(serde_json::to_value(&report)?))?;
        self.send(&WorkerToHub::Report(Box::new(ReportMessage { report })))
    }

    /// Plays one assistant turn ended by a result of error `subtype`.
    fn fail_turn(&mut self, subtype: &str) -> io::Result<()> {
        self.assistant(None)?;
        self.result(subtype, 1, None)
    }

    /// Forwards each hub message read from `input` until a `cancel` or the
    /// end of input.
    ///
    /// # Errors
    ///
    /// Returns the error of reading or writing a line, and `InvalidData`
    /// for a line that is no hub message.
    fn echo_until_cancel(&mut self, input: impl BufRead) -> io::Result<()> {
        for line in input.lines() {
            let message: HubToWorker = serde_json::from_str(&line?)?;
            self.event(json!({
                "type": "fake_worker.received",
                "message": serde_json::to_value(&message)?,
            }))?;
            if let HubToWorker::Control(HubControl::Cancel {}) = message {
                break;
            }
        }
        Ok(())
    }
}

/// Writes to every page of [`OOM_BYTES`] of memory and holds it until all
/// are written, so a memory cap below that kills the process.
fn fill_memory() {
    let mut memory = vec![0_u8; OOM_BYTES];
    for page in memory.chunks_mut(PAGE_BYTES) {
        page[0] = 1;
    }
    std::hint::black_box(&memory);
}

/// The token usage of `turns` assistant turns.
fn usage(turns: u64) -> Value {
    json!({
        "input_tokens": TURN_INPUT_TOKENS * turns,
        "output_tokens": TURN_OUTPUT_TOKENS * turns,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
    })
}

/// The report of a Run that met its one criterion.
///
/// # Errors
///
/// Returns the key error should `c1` stop being a criterion key.
fn report() -> io::Result<AgentReport> {
    let id: CriterionKey = "c1".parse().map_err(io::Error::other)?;
    Ok(AgentReport {
        verdict: Verdict::Pass,
        criteria: vec![CriterionReport {
            id,
            outcome: Outcome::Met,
            evidence_refs: vec!["fake-worker report".to_owned()],
        }],
        changed_paths: Vec::new(),
        artifacts: Vec::new(),
        followups: Vec::new(),
        summary: "The fake worker played its scenario.".to_owned(),
        question_set: None,
    })
}
