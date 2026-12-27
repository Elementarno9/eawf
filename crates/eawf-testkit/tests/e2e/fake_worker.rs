//! The scripted fake worker: it names its scenarios on a bad command
//! line, and each scenario prints only lines the worker protocol admits,
//! opening with a `hello` and ending as its name says, except `bad_line`,
//! whose one bad line the protocol refuses as `protocol_violation`;
//! `sleep` forwards each hub message it reads and stops at `cancel`.

use std::collections::BTreeSet;
use std::error::Error;
use std::io::{BufRead, BufReader, Lines, Write};
use std::process::{ChildStdout, Output, Stdio};

use eawf_layout::process::command;
use eawf_model::run::RunExitClass;
use eawf_model::worker::{
    AgentReport, AuthSource, HubControl, HubToWorker, SteerPriority, WorkerToHub,
};
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

const FAKE_WORKER: &str = env!("CARGO_BIN_EXE_fake-worker");

/// What one scenario prints and how it exits.
struct Expected {
    /// The scenario's name.
    scenario: &'static str,
    /// The exit status.
    status: i32,
    /// The login the `hello` names.
    auth: AuthSource,
    /// The assistant turns forwarded.
    turns: usize,
    /// The subtype of the forwarded result, if one is forwarded.
    result: Option<&'static str>,
    /// The error the last assistant turn carries, if any.
    assistant_error: Option<&'static str>,
    /// Whether a rejected rate limit event is forwarded.
    rate_limited: bool,
    /// Whether the last line is a report.
    report: bool,
    /// Whether one line is refused.
    bad_line: bool,
}

const fn expect(scenario: &'static str, turns: usize, result: Option<&'static str>) -> Expected {
    Expected {
        scenario,
        status: 0,
        auth: AuthSource::Subscription,
        turns,
        result,
        assistant_error: None,
        rate_limited: false,
        report: false,
        bad_line: false,
    }
}

/// Every scenario but `sleep`, which [`sleep_forwards_hub_messages_until_cancel`]
/// converses with.
const SCENARIOS: [Expected; 15] = [
    Expected {
        report: true,
        ..expect("report", 1, Some("success"))
    },
    expect("no_report", 1, Some("success")),
    Expected {
        bad_line: true,
        ..expect("bad_line", 0, None)
    },
    Expected {
        auth: AuthSource::ThirdParty,
        report: true,
        ..expect("wrong_auth", 1, Some("success"))
    },
    expect("error_during_execution", 1, Some("error_during_execution")),
    expect("error_max_turns", 1, Some("error_max_turns")),
    expect("error_max_budget_usd", 1, Some("error_max_budget_usd")),
    expect(
        "error_max_structured_output_retries",
        1,
        Some("error_max_structured_output_retries"),
    ),
    Expected {
        assistant_error: Some("rate_limit"),
        rate_limited: true,
        ..expect("rate_limit", 1, Some("error_during_execution"))
    },
    Expected {
        assistant_error: Some("authentication_failed"),
        ..expect("auth_failure", 1, Some("error_during_execution"))
    },
    Expected {
        auth: AuthSource::None,
        assistant_error: Some("authentication_failed"),
        ..expect("no_login", 1, Some("error_during_execution"))
    },
    Expected {
        auth: AuthSource::None,
        report: true,
        ..expect("no_login_report", 1, Some("success"))
    },
    Expected {
        status: 3,
        ..expect("crash", 1, None)
    },
    Expected {
        status: 4,
        ..expect("oom", 1, None)
    },
    Expected {
        report: true,
        ..expect("usage", 3, Some("success"))
    },
];

fn run(args: &[&str]) -> Result<Output, Box<dyn Error>> {
    Ok(command(FAKE_WORKER)
        .args(args)
        .stdin(Stdio::null())
        .output()?)
}

/// The scenario names a bad command line lists.
fn listed_scenarios() -> Result<BTreeSet<String>, Box<dyn Error>> {
    let output = run(&[])?;
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr)?;
    let names = stderr
        .lines()
        .find_map(|line| line.strip_prefix("scenarios: "))
        .ok_or("no scenario list on standard error")?;
    Ok(names.split(' ').map(str::to_owned).collect())
}

/// The usage counts of a forwarded provider message.
fn tokens(usage: &Value) -> (u64, u64) {
    (
        usage["input_tokens"].as_u64().unwrap_or(0),
        usage["output_tokens"].as_u64().unwrap_or(0),
    )
}

/// Checks the lines `expected.scenario` printed against what it scripts.
fn check(expected: &Expected, output: &Output) -> TestResult {
    let scenario = expected.scenario;
    assert_eq!(output.status.code(), Some(expected.status), "{scenario}");
    let stdout = String::from_utf8(output.stdout.clone())?;
    let mut messages = Vec::new();
    let mut refused = Vec::new();
    for line in stdout.lines() {
        match WorkerToHub::parse(line) {
            Ok(message) => messages.push(message),
            Err(violation) => refused.push(violation.exit_class()),
        }
    }
    assert_eq!(
        refused.len(),
        usize::from(expected.bad_line),
        "{scenario}: refused lines"
    );
    assert!(
        refused
            .iter()
            .all(|class| *class == RunExitClass::ProtocolViolation),
        "{scenario}"
    );

    let Some(WorkerToHub::Hello(hello)) = messages.first() else {
        return Err(format!("{scenario}: the first line is no hello").into());
    };
    assert_eq!(hello.auth_source, expected.auth, "{scenario}");
    let mut payloads = Vec::new();
    let mut reports: Vec<&AgentReport> = Vec::new();
    for message in &messages[1..] {
        match message {
            WorkerToHub::Event(event) => payloads.push(&event.payload),
            WorkerToHub::Report(report) => reports.push(&report.report),
            WorkerToHub::Hello(_) | WorkerToHub::GuardJudge(_) | WorkerToHub::ToolCall(_) => {
                return Err(format!("{scenario}: unexpected {message:?}").into());
            }
        }
    }
    assert_eq!(
        payloads.first().map(|payload| &payload["subtype"]),
        Some(&Value::from("init")),
        "{scenario}: the session start follows the hello"
    );
    let of_type = |kind: &str| -> Vec<&Value> {
        payloads
            .iter()
            .copied()
            .filter(|payload| payload["type"] == kind)
            .collect()
    };

    let assistants = of_type("assistant");
    assert_eq!(assistants.len(), expected.turns, "{scenario}: turns");
    let errors: Vec<&str> = assistants
        .iter()
        .filter_map(|payload| payload["error"].as_str())
        .collect();
    assert_eq!(
        errors,
        Vec::from_iter(expected.assistant_error),
        "{scenario}"
    );

    let rejected = of_type("rate_limit_event")
        .iter()
        .filter(|payload| payload["rate_limit_info"]["status"] == "rejected")
        .count();
    assert_eq!(rejected, usize::from(expected.rate_limited), "{scenario}");

    let results = of_type("result");
    let subtypes: Vec<&str> = results
        .iter()
        .filter_map(|payload| payload["subtype"].as_str())
        .collect();
    assert_eq!(subtypes, Vec::from_iter(expected.result), "{scenario}");
    if let Some(result) = results.first() {
        let summed = assistants
            .iter()
            .map(|payload| tokens(&payload["message"]["usage"]))
            .fold((0, 0), |sum, turn| (sum.0 + turn.0, sum.1 + turn.1));
        assert_eq!(tokens(&result["usage"]), summed, "{scenario}: usage");
        assert!(summed.0 > 0 && summed.1 > 0, "{scenario}: usage");
        assert_eq!(result["is_error"], expected.result != Some("success"));
    }

    assert_eq!(reports.len(), usize::from(expected.report), "{scenario}");
    if let Some(report) = reports.first() {
        assert!(
            matches!(messages.last(), Some(WorkerToHub::Report(_))),
            "{scenario}: the report is the last line"
        );
        let structured = results
            .first()
            .map(|result| result["structured_output"].clone());
        assert_eq!(
            structured,
            Some(serde_json::to_value(report)?),
            "{scenario}"
        );
    }
    Ok(())
}

#[test]
fn plays_each_scenario() -> TestResult {
    let mut tested: BTreeSet<String> = SCENARIOS
        .iter()
        .map(|expected| expected.scenario.to_owned())
        .collect();
    tested.insert("sleep".to_owned());
    assert_eq!(listed_scenarios()?, tested);
    for expected in &SCENARIOS {
        check(expected, &run(&[expected.scenario])?)?;
    }
    sleep_forwards_hub_messages_until_cancel()
}

/// Reads the next line of `lines` as a protocol message.
fn next_message(lines: &mut Lines<BufReader<ChildStdout>>) -> Result<WorkerToHub, Box<dyn Error>> {
    let line = lines.next().ok_or("the worker closed its output")??;
    Ok(WorkerToHub::parse(&line)?)
}

/// Reads the next line of `lines` as the event forwarding `sent`.
fn expect_forwarded(lines: &mut Lines<BufReader<ChildStdout>>, sent: &HubToWorker) -> TestResult {
    let WorkerToHub::Event(event) = next_message(lines)? else {
        return Err("the worker forwarded no event".into());
    };
    assert_eq!(event.payload["type"], "fake_worker.received");
    let received: HubToWorker = serde_json::from_value(event.payload["message"].clone())?;
    assert_eq!(&received, sent);
    Ok(())
}

/// `sleep` stays live while it forwards a steer and an interrupt, and
/// exits 0 after forwarding a cancel, with its input still open.
fn sleep_forwards_hub_messages_until_cancel() -> TestResult {
    let mut child = command(FAKE_WORKER)
        .arg("sleep")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("no worker input")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no worker output")?).lines();
    assert!(matches!(next_message(&mut lines)?, WorkerToHub::Hello(_)));
    assert!(matches!(next_message(&mut lines)?, WorkerToHub::Event(_)));

    let messages = [
        HubToWorker::Control(HubControl::Steer {
            priority: SteerPriority::Now,
            text: "look again".to_owned(),
        }),
        HubToWorker::Control(HubControl::Interrupt {}),
        HubToWorker::Control(HubControl::Cancel {}),
    ];
    for message in &messages {
        assert!(
            child.try_wait()?.is_none(),
            "sleep ended before {message:?}"
        );
        serde_json::to_writer(&mut stdin, message)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        expect_forwarded(&mut lines, message)?;
    }
    assert!(lines.next().is_none(), "sleep wrote after the cancel");
    assert_eq!(child.wait()?.code(), Some(0));
    drop(stdin);
    Ok(())
}

#[test]
fn refuses_a_bad_command_line() -> TestResult {
    for args in [&[][..], &["nap"], &["report", "sleep"], &[""]] {
        let output = run(args)?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8(output.stderr)?.starts_with("usage: fake-worker <scenario>"));
    }
    Ok(())
}

#[test]
fn sleep_ends_at_the_end_of_input() -> TestResult {
    let output = run(&["sleep"])?;
    assert_eq!(output.status.code(), Some(0));
    let lines: Vec<String> = String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 2, "hello and the session start only");
    for line in &lines {
        WorkerToHub::parse(line)?;
    }
    Ok(())
}

#[test]
fn sleep_refuses_a_line_that_is_no_hub_message() -> TestResult {
    let mut child = command(FAKE_WORKER)
        .arg("sleep")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("no worker input")?;
    stdin.write_all(b"{\"kind\":\"nap\"}\n")?;
    drop(stdin);
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8(output.stdout)?.lines().count(), 2);
    Ok(())
}
