//! A scripted worker for the hub's runtime tests: it speaks the worker
//! protocol over standard input and output and plays one named scenario,
//! so no test needs a provider login.
//!
//! Usage: `fake-worker <scenario>`, `fake-worker audit <folder>`,
//! `fake-worker work|fail|blocked <path>...` or
//! `fake-worker <entry> --sdk-dir <folder>`.
//!
//! The last form is the command line the hub gives Node.js, so a copy of this
//! program named `node` stands in for a Claude worker. It reads the packet in
//! its Run contract and knows nothing else of its work:
//!
//! - For a Task it writes the first write claim that is a file, with the key
//!   of the Task in it, and ends as `report` with that path and with each
//!   criterion of the packet met. A line `fake: <behaviour>` in the intent
//!   picks another end: `unlisted` changes a second file beside that one and
//!   does not report it, `blocked` ends as the scenario of that name, and
//!   `crash` does so once the file is written.
//! - For an audit it ends as `report` with a verdict that calls each criterion
//!   of each Task met.
//! - A packet without what this needs is an error.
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
//! | `audit` | it saves its first input line as `told-<n>` in `<folder>`, `<n>` the first free number from 1, then ends as `report` with the text of `summary-<n>` there as the summary; with no such file, as `crash` |
//! | `work` | as `report`, naming each `<path>` as one it changed |
//! | `fail` | as `work`, with the verdict `fail` and the criterion not met |
//! | `blocked` | as `fail`, with the verdict `blocked` and a question set titled "Pick the parser" |
//!
//! Every line written is flushed at once, so a reader sees it while the
//! worker runs. The hub messages `sleep` reads are not answered.
//!
//! Exit status: 0 when the scenario ends as scripted; 3 for `crash`; 4
//! for an `oom` no memory cap killed; 1
//! when standard output cannot be written, `sleep` reads a line that is
//! no hub message or a packet lacks a part; 2 on a bad command line, printing the usage and the
//! scenario names to standard error.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_model::finding::{AuditVerdict, AuditedCriterion};
use eawf_model::keys::{CriterionKey, TaskKey};
use eawf_model::question::QuestionSet;
use eawf_model::rows::RepoPath;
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

/// The scenario that takes a folder.
const AUDIT: &str = "audit";

/// The scenarios that take paths, each with the verdict of its report.
const WORKS: [(&str, Verdict); 3] = [
    ("work", Verdict::Pass),
    ("fail", Verdict::Fail),
    ("blocked", Verdict::Blocked),
];

/// The option by which the hub names the SDK folder to Node.js.
const SDK_DIR: &str = "--sdk-dir";

/// What begins the line of an intent that picks a behaviour.
const BEHAVIOUR: &str = "fake: ";

/// The summary of every report but that of an audit.
const SUMMARY: &str = "The fake worker played its scenario.";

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
    let mut worker = Worker {
        out: io::stdout().lock(),
        sent: 0,
        changed: Vec::new(),
        verdict: Verdict::Pass,
        criteria: None,
    };
    if let [_, option, _] = args.as_slice()
        && option == SDK_DIR
    {
        return ended(launched(io::stdin().lock(), &mut worker));
    }
    if let [name, folder] = args.as_slice()
        && name == AUDIT
    {
        return ended(audit(Path::new(folder), &mut worker));
    }
    if let [name, paths @ ..] = args.as_slice()
        && let Some((_, verdict)) = WORKS.iter().find(|(known, _)| known == name)
    {
        worker.verdict = *verdict;
        return ended(work(paths, &mut worker));
    }
    let scenario = match args.as_slice() {
        [name] => SCENARIOS
            .iter()
            .find(|(known, _)| known == name)
            .map(|&(_, scenario)| scenario),
        _ => None,
    };
    let Some(scenario) = scenario else {
        let names: Vec<&str> = SCENARIOS.iter().map(|&(name, _)| name).collect();
        let works = WORKS.map(|(name, _)| name).join("|");
        eprintln!(
            "usage: fake-worker <scenario> | {AUDIT} <folder> | {works} <path>... | <entry> {SDK_DIR} <folder>"
        );
        eprintln!("scenarios: {}", names.join(" "));
        return ExitCode::from(2);
    };
    ended(play(scenario, &mut worker))
}

/// The exit status of a scenario that came to `played`; an error is printed.
fn ended(played: io::Result<ExitCode>) -> ExitCode {
    match played {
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
        Scenario::Report | Scenario::WrongAuth | Scenario::NoLoginReport => {
            worker.finish(1, SUMMARY)?
        }
        Scenario::Usage => worker.finish(3, SUMMARY)?,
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

/// Plays one turn of `audit` in `folder`.
///
/// # Errors
///
/// Returns the error of reading or writing a line or a file.
fn audit(folder: &Path, worker: &mut Worker<impl Write>) -> io::Result<ExitCode> {
    let mut told = String::new();
    io::stdin().lock().read_line(&mut told)?;
    let mut number = 1;
    while folder.join(format!("told-{number}")).exists() {
        number += 1;
    }
    std::fs::write(folder.join(format!("told-{number}")), told)?;
    let summary = folder.join(format!("summary-{number}"));
    if !summary.exists() {
        return play(Scenario::Crash, worker);
    }
    worker.hello(AuthSource::Subscription)?;
    worker.init()?;
    worker.finish(1, &std::fs::read_to_string(summary)?)?;
    Ok(ExitCode::SUCCESS)
}

/// Plays `report` for the changed `paths`.
///
/// # Errors
///
/// Returns the error of writing a line, and that of a path no report may
/// name.
fn work(paths: &[String], worker: &mut Worker<impl Write>) -> io::Result<ExitCode> {
    for path in paths {
        let path = RepoPath::try_from(path.clone()).map_err(io::Error::other)?;
        worker.changed.push(path);
    }
    play(Scenario::Report, worker)
}

/// Does what the packet of the Run contract asks for, the first line of
/// `input`.
///
/// # Errors
///
/// Returns the error of reading or writing a line or a file, and `InvalidData`
/// for a contract or a packet that lacks what the work needs.
fn launched(mut input: impl BufRead, worker: &mut Worker<impl Write>) -> io::Result<ExitCode> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let contract: Value = serde_json::from_str(&line)?;
    let field = |name: &str| {
        let value = contract[name].as_str();
        value.ok_or_else(|| lacks(&format!("the Run contract has no {name}")))
    };
    let (packet, folder) = (field("prompt")?, Path::new(field("cwd")?));
    if packet.starts_with("# Audit of ") {
        worker.criteria = Some(Vec::new());
        let verdict = serde_json::to_string(&all_met(packet)?)?;
        worker.hello(AuthSource::Subscription)?;
        worker.init()?;
        worker.finish(1, &verdict)?;
        return Ok(ExitCode::SUCCESS);
    }
    let asked = Asked::read(packet)?;
    let file = asked
        .claims
        .iter()
        .find(|claim| !claim.ends_with('/') && !folder.join(claim).is_dir())
        .ok_or_else(|| lacks("the packet claims no file"))?;
    let behaviour = asked.behaviour.as_deref();
    let scenario = match behaviour {
        None | Some("unlisted") => Scenario::Report,
        Some("blocked") => {
            worker.verdict = Verdict::Blocked;
            Scenario::Report
        }
        Some("crash") => Scenario::Crash,
        Some(other) => return Err(lacks(&format!("no behaviour is named {other:?}"))),
    };
    let text = format!("{}\n", asked.task);
    let path = folder.join(file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, &text)?;
    if behaviour == Some("unlisted") {
        std::fs::write(folder.join(format!("{file}.unlisted")), &text)?;
    }
    let file = RepoPath::try_from(file.clone()).map_err(io::Error::other)?;
    worker.changed.push(file);
    worker.criteria = Some(asked.criteria);
    play(scenario, worker)
}

/// The error of a contract or a packet that is wrong as `what` says.
fn lacks(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// What the packet of a Task asks for.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    /// The Task.
    task: TaskKey,
    /// What its intent has after [`BEHAVIOUR`].
    behaviour: Option<String>,
    /// Its criteria.
    criteria: Vec<CriterionKey>,
    /// The paths it may change.
    claims: Vec<String>,
}

impl Asked {
    /// Reads `packet`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidData` when it names no Task, no criterion or no write
    /// claim, and the error of one in a form this program does not read.
    fn read(packet: &str) -> io::Result<Self> {
        let first = packet.lines().next().unwrap_or_default();
        let task = first
            .strip_prefix("# Task ")
            .ok_or_else(|| lacks("the packet names no Task"))?;
        let asked = Self {
            task: task.parse().map_err(io::Error::other)?,
            behaviour: part(packet, "## Intent")
                .find_map(|line| line.strip_prefix("> ")?.strip_prefix(BEHAVIOUR))
                .map(str::to_owned),
            criteria: criteria(part(packet, "## Criteria"))?,
            claims: part(packet, "## Write claims")
                .filter_map(|line| line.strip_prefix("- "))
                .map(unquoted)
                .collect::<io::Result<_>>()?,
        };
        if asked.criteria.is_empty() {
            return Err(lacks("the packet has no criterion"));
        }
        if asked.claims.is_empty() {
            return Err(lacks("the packet has no write claim"));
        }
        Ok(asked)
    }
}

/// The verdict that calls each criterion met that the packet of an audit names.
///
/// # Errors
///
/// Returns `InvalidData` when it names no Task, or one without a criterion.
fn all_met(packet: &str) -> io::Result<AuditVerdict> {
    let mut found = Vec::new();
    for heading in packet.lines().filter(|line| line.starts_with("## Task ")) {
        let words = heading.trim_start_matches("## Task ");
        let task = words.split_once(": ").map_or(words, |parts| parts.0);
        let task: TaskKey = task.parse().map_err(io::Error::other)?;
        let listed = part(packet, heading)
            .skip_while(|line| *line != "Criteria:")
            .skip(2)
            .take_while(|line| !line.is_empty());
        let criteria = criteria(listed)?;
        if criteria.is_empty() {
            return Err(lacks(&format!("the packet has no criterion of {task}")));
        }
        found.extend(criteria.into_iter().map(|criterion| AuditedCriterion {
            task: task.clone(),
            criterion,
            outcome: Outcome::Met,
            evidence: Some("fake-worker audit".to_owned()),
        }));
    }
    if found.is_empty() {
        return Err(lacks("the packet names no Task"));
    }
    Ok(AuditVerdict {
        criteria: found,
        findings: Vec::new(),
    })
}

/// The lines of `packet` below its line `heading`, up to the next heading.
fn part<'p>(packet: &'p str, heading: &str) -> impl Iterator<Item = &'p str> {
    packet
        .lines()
        .skip_while(move |line| *line != heading)
        .skip(1)
        .take_while(|line| !line.starts_with('#'))
}

/// The criteria the items of `lines` name.
///
/// # Errors
///
/// Returns the key error of an item that begins with no criterion.
fn criteria<'p>(lines: impl Iterator<Item = &'p str>) -> io::Result<Vec<CriterionKey>> {
    lines
        .filter_map(|line| line.strip_prefix("- "))
        .map(|item| {
            let id = item.split_once(": ").map_or(item, |parts| parts.0);
            id.parse().map_err(io::Error::other)
        })
        .collect()
}

/// The text a packet has in double quotes as `text`.
///
/// # Errors
///
/// Returns `InvalidData` for one with an escape, which no fixture needs.
fn unquoted(text: &str) -> io::Result<String> {
    text.strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .filter(|text| !text.contains('\\'))
        .map(str::to_owned)
        .ok_or_else(|| {
            lacks(&format!(
                "the packet has a path this worker cannot read: {text}"
            ))
        })
}

/// The writing end of the protocol.
struct Worker<W> {
    /// Where the lines go.
    out: W,
    /// The provider messages forwarded so far, which numbers their ids.
    sent: u64,
    /// The paths its report names as changed.
    changed: Vec<RepoPath>,
    /// The verdict of its report.
    verdict: Verdict,
    /// The criteria its report names; `None` for `c1` alone.
    criteria: Option<Vec<CriterionKey>>,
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

    /// Plays `turns` assistant turns, a `success` result and the report
    /// with `summary`.
    fn finish(&mut self, turns: u64, summary: &str) -> io::Result<()> {
        for _ in 0..turns {
            self.assistant(None)?;
        }
        let mut report = report(summary)?;
        report.changed_paths.clone_from(&self.changed);
        report.verdict = self.verdict;
        if let Some(criteria) = &self.criteria {
            report.criteria = criteria.iter().cloned().map(met).collect();
        }
        if matches!(self.verdict, Verdict::Fail | Verdict::Blocked) {
            report.criteria[0].outcome = Outcome::Unmet;
        }
        if self.verdict == Verdict::Blocked {
            report.question_set = Some(questions()?);
        }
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

/// The question set of a `blocked` report.
///
/// # Errors
///
/// Returns the error of a set that is none any more.
fn questions() -> io::Result<QuestionSet> {
    let scope = ["eawf", "://ABC/task/ABC-0001"].concat();
    Ok(serde_json::from_value(json!({
        "key": "QSET-0001", "revision": 1, "title": "Pick the parser",
        "intro": "Two parsers fit, and the plan names none.", "scope_ref": scope,
        "asked_by": {"principal": "worker", "run": null}, "questions": ["ACT-0001"],
        "bulk": {"all_recommended": false},
    }))?)
}

/// The report of a Run that met its one criterion, with `summary`.
///
/// # Errors
///
/// Returns the key error should `c1` stop being a criterion key.
fn report(summary: &str) -> io::Result<AgentReport> {
    let id: CriterionKey = "c1".parse().map_err(io::Error::other)?;
    Ok(AgentReport {
        verdict: Verdict::Pass,
        criteria: vec![met(id)],
        changed_paths: Vec::new(),
        artifacts: Vec::new(),
        followups: Vec::new(),
        summary: summary.to_owned(),
        question_set: None,
    })
}

/// The report that the criterion `id` is met.
fn met(id: CriterionKey) -> CriterionReport {
    CriterionReport {
        id,
        outcome: Outcome::Met,
        evidence_refs: vec!["fake-worker report".to_owned()],
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::num::NonZeroU32;
    use std::path::Path;
    use std::process::ExitCode;

    use eawf_hub::worker::packet::{self, Audit, AuditTask, Left, Packet};
    use eawf_model::finding::AuditVerdict;
    use eawf_model::rows::{ObjectId, RepoPath, TaskRow};
    use eawf_model::seal::Outcome;
    use eawf_model::worker::{AgentReport, Verdict, WorkerToHub};
    use serde_json::{Value, json};

    use super::{CRASH_STATUS, Worker, launched};

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// A Task with `intent`, the criteria `c1` and `c2` and `claims`.
    fn row(key: &str, intent: &str, claims: &Value) -> TestResult<TaskRow> {
        Ok(serde_json::from_value(json!({
            "key": key, "title": "t", "kind": "feature", "origin": null,
            "intent": intent, "write_claims": claims, "batch": "BAT-0001", "status": "PLANNED",
            "criteria": [
                {"id": "c1", "text": "it works\n- c9: \"no criterion\"", "gate_ids": ["G-01"]},
                {"id": "c2", "text": "it is read"},
            ],
            "gates": [{"id": "G-01", "argv": ["just", "test"]}],
        }))?)
    }

    /// The packet the hub makes for `row`.
    fn packet_of(row: &TaskRow) -> TestResult<String> {
        Ok(packet::render(&Packet {
            task: &row.key,
            title: &row.title,
            intent: &row.intent,
            criteria: &row.criteria,
            gates: &row.gates,
            write_claims: &row.write_claims,
            in_batch: true,
            left: &Left::Files(Vec::new()),
            lost: None,
            reason: None,
            jail: None,
        })?)
    }

    /// Gives `packet` to a worker in `folder` and returns how it exits and its
    /// report, if it gives one.
    fn play(packet: &str, folder: &Path) -> TestResult<(ExitCode, Option<AgentReport>)> {
        let mut contract = json!({"prompt": packet, "cwd": folder}).to_string();
        contract.push('\n');
        let mut worker = Worker {
            out: Vec::new(),
            sent: 0,
            changed: Vec::new(),
            verdict: Verdict::Pass,
            criteria: None,
        };
        let status = launched(contract.as_bytes(), &mut worker)?;
        let said = String::from_utf8(worker.out)?;
        let last = said.lines().last().map(WorkerToHub::parse).transpose()?;
        let report = match last {
            Some(WorkerToHub::Report(message)) => Some(message.report),
            _ => None,
        };
        Ok((status, report))
    }

    /// The criteria of `report`, each with its outcome.
    fn outcomes(report: &AgentReport) -> Vec<(&str, Outcome)> {
        let criteria = report.criteria.iter();
        criteria.map(|one| (one.id.as_str(), one.outcome)).collect()
    }

    #[test]
    fn writes_the_first_file_it_may_and_reports_each_criterion_met() -> TestResult {
        let folder = tempfile::tempdir()?;
        std::fs::create_dir(folder.path().join("docs"))?;
        let claims = json!(["notes/", "docs", "src/new/a.txt", "src/b.txt"]);
        // A heading and a claim that stand in text are none.
        let intent = "why\n## Write claims\n- \"src/other.txt\"";

        let (status, report) = play(
            &packet_of(&row("ABC-0007", intent, &claims)?)?,
            folder.path(),
        )?;

        assert_eq!(status, ExitCode::SUCCESS);
        let report = report.ok_or("no report")?;
        assert_eq!(report.verdict, Verdict::Pass);
        let changed: Vec<&str> = report.changed_paths.iter().map(RepoPath::as_str).collect();
        assert_eq!(changed, ["src/new/a.txt"]);
        assert_eq!(
            outcomes(&report),
            [("c1", Outcome::Met), ("c2", Outcome::Met)]
        );
        let written = std::fs::read_to_string(folder.path().join("src/new/a.txt"))?;
        assert_eq!(written, "ABC-0007\n");
        assert!(!folder.path().join("src/b.txt").exists());
        Ok(())
    }

    #[test]
    fn plays_the_behaviour_its_intent_names() -> TestResult {
        let played = |behaviour: &str| {
            let folder = tempfile::tempdir()?;
            let intent = format!("why\nfake: {behaviour}");
            let row = row("ABC-0001", &intent, &json!(["a"]))?;
            let (status, report) = play(&packet_of(&row)?, folder.path())?;
            assert!(folder.path().join("a").exists(), "{behaviour}");
            let has_more = folder.path().join("a.unlisted").exists();
            Ok::<_, Box<dyn Error>>((status, report, has_more))
        };

        let (_, report, has_more) = played("unlisted")?;
        let report = report.ok_or("no report")?;
        assert!(has_more);
        assert_eq!(
            (report.verdict, report.changed_paths.len()),
            (Verdict::Pass, 1)
        );

        let (_, report, has_more) = played("blocked")?;
        let report = report.ok_or("no report")?;
        assert!(!has_more);
        assert_eq!(report.verdict, Verdict::Blocked);
        assert!(report.question_set.is_some());

        let (status, report, _) = played("crash")?;
        assert_eq!(status, ExitCode::from(CRASH_STATUS));
        assert_eq!(report, None);

        assert!(played("dance").is_err());
        Ok(())
    }

    #[test]
    fn refuses_a_packet_without_claims_or_criteria() -> TestResult {
        let folder = tempfile::tempdir()?;
        let whole = row("ABC-0001", "why", &json!(["a"]))?;
        let mut no_claims = whole.clone();
        no_claims.write_claims.clear();
        let mut no_criteria = whole.clone();
        no_criteria.criteria.clear();
        let mut no_file = whole;
        no_file.write_claims = row("ABC-0001", "why", &json!(["src/"]))?.write_claims;
        for row in [no_claims, no_criteria, no_file] {
            assert!(play(&packet_of(&row)?, folder.path()).is_err(), "{row:?}");
        }
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn calls_each_criterion_of_each_audited_task_met() -> TestResult {
        let folder = tempfile::tempdir()?;
        let rows = [
            row("ABC-0001", "why\n## Task ABC-0009: \"none\"", &json!(["a"]))?,
            row("ABC-0002", "why", &json!(["b"]))?,
        ];
        let tasks: Vec<AuditTask<'_>> = rows
            .iter()
            .map(|row| AuditTask {
                row,
                gates: Vec::new(),
                kept: vec!["refs/eawf/kept/ABC-0001/RUN-00000001".to_owned()],
                left_out: vec!["c9: none".to_owned()],
            })
            .collect();
        let (from, to) = (
            ObjectId::try_from("1".repeat(40))?,
            ObjectId::try_from("2".repeat(40))?,
        );
        let text = packet::audit(&Audit {
            batch: &"BAT-0001".parse()?,
            round: NonZeroU32::MIN,
            range: (&from, &to),
            tasks: &tasks,
            changed: &[],
            deleted: &[],
            diffs: &[],
            open: &[],
            fixed: &[],
            since: None,
            jail: None,
        })?;

        let (_, report) = play(&text, folder.path())?;

        let report = report.ok_or("no report")?;
        assert!(report.criteria.is_empty() && report.changed_paths.is_empty());
        let said: AuditVerdict = serde_json::from_str(&report.summary)?;
        let met: Vec<String> = said
            .criteria
            .iter()
            .filter(|one| one.outcome == Outcome::Met)
            .map(|one| format!("{} {}", one.task, one.criterion))
            .collect();
        assert_eq!(
            met,
            ["ABC-0001 c1", "ABC-0001 c2", "ABC-0002 c1", "ABC-0002 c2"]
        );
        assert!(said.findings.is_empty());
        Ok(())
    }
}
