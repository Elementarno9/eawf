//! The worker Run verbs through the built binary. `eawf run dispatch`,
//! `eawf run show` and `eawf run cancel` run against a stand-in hub on a test home's socket,
//! which answers the connect ping ready and each verb's call with the
//! answer the hub gives in that case and hands back the request it read,
//! so each test proves the request the verb sends, its exit status and its
//! output. `eawf run report` reads a report record the test writes into the
//! repository's log, with no hub.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};

use eawf_layout::process::command;
use eawf_layout::{Class, Endpoint, Instance, Repo, RuntimeKind};
use eawf_model::error::{DomainError, ErrorCode, ExitCode, RefusalEnvelope};
use eawf_model::keys::RunKey;
use eawf_model::projection::{ERROR_OUTPUT_FACT, ProjectionRow, RouteProjection, TruthField};
use eawf_model::runtime_ops::{RunControlAnswer, RunControlKind};
use eawf_model::seal::Outcome;
use eawf_model::status::RunStatus;
use eawf_model::worker::{AgentReport, Artifact, ArtifactKind, CriterionReport, Verdict};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, RunReport, WriterInfo};
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The Task the tests dispatch.
const TASK: &str = "ABC-0001";

/// The Run the stand-in hub queues or cancels.
pub(crate) const RUN: &str = "RUN-00000001";

/// What the stand-in hub answers to one verb call: the `result` of the
/// JSON-RPC response.
pub(crate) type Answer = fn(&Value) -> TestResult<Value>;

/// Makes `dir` a managed repository: a git repository whose main
/// checkout holds the state folder.
pub(crate) fn managed_repo(dir: &Path) -> TestResult {
    let status = command("git")
        .args(["init", "--quiet", "--initial-branch=main"])
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err("git init failed".into());
    }
    fs::create_dir_all(dir.join(Repo::SEAL_DIR_REL))?;
    Ok(())
}

/// Binds the socket of `home` and serves `connections` connections, each
/// one connect ping and one verb call answered by `answer`.
///
/// Returns the thread, which yields each verb request it read: method and
/// params.
pub(crate) fn stand_in_hub(
    home: &TestHome,
    connections: usize,
    answer: Answer,
) -> TestResult<JoinHandle<Result<Vec<Value>, String>>> {
    let Endpoint::Socket(socket) = &home.roots().endpoint else {
        return Err("a test home has a socket".into());
    };
    if let Some(folder) = socket.parent() {
        fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(socket)?;
    Ok(thread::spawn(move || {
        let text = |error: &dyn Error| error.to_string();
        let mut requests = Vec::new();
        for _ in 0..connections {
            let (stream, _) = listener.accept().map_err(|error| text(&error))?;
            let mut writer = stream.try_clone().map_err(|error| text(&error))?;
            let mut lines = BufReader::new(stream).lines();
            for index in 0..2 {
                let line = lines
                    .next()
                    .ok_or("the client closed before its call")?
                    .map_err(|error| text(&error))?;
                let request: Value = serde_json::from_str(&line).map_err(|error| text(&error))?;
                let result = if index == 0 {
                    json!({"protocol": "1.0", "state": "ready"})
                } else {
                    let result = answer(&request).map_err(|error| error.to_string())?;
                    requests.push(json!({
                        "method": request["method"],
                        "params": request["params"],
                    }));
                    result
                };
                let response = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                writeln!(writer, "{response}").map_err(|error| text(&error))?;
            }
        }
        Ok(requests)
    }))
}

/// Returns the `eawf` command that runs `args` in `repo` against `home`.
pub(crate) fn eawf(home: &TestHome, repo: &Path, args: &[&str]) -> Command {
    let mut command = command(env!("CARGO_BIN_EXE_eawf"));
    home.select(&mut command)
        .args(args)
        .current_dir(repo)
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null());
    command
}

/// Runs `command` and returns its output.
pub(crate) fn run(mut command: Command) -> TestResult<Output> {
    Ok(command.output()?)
}

/// Returns the one JSON document on stdout of `output`.
pub(crate) fn document(output: &Output) -> TestResult<Value> {
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The refusal of a dispatch whose Run the free memory cannot take: the
/// Run is queued, and the refusal names it.
fn admission_refused(_request: &Value) -> TestResult<Value> {
    let error = DomainError {
        code: ErrorCode::RunAdmissionRefused,
        message: format!(
            "{RUN} waits for memory: available 1024 MB, reserve 2048 MB, estimate 4096 MB"
        ),
        entity_ref: Some(RUN.to_owned()),
        guard: None,
        remediation: "free memory or lower hub.max_runs; the Run starts once admission lets it"
            .to_owned(),
    };
    Ok(json!({
        "status": "refused",
        "operation": "runtime.task.dispatch",
        "errors": [error],
    }))
}

/// The answer of a cancel once the Run has ended.
fn cancelled(request: &Value) -> TestResult<Value> {
    let run: RunKey = serde_json::from_value(request["params"]["run"].clone())?;
    Ok(serde_json::to_value(RunControlAnswer {
        run,
        control: RunControlKind::Cancel,
        status: RunStatus::Cancelled,
        replayed: false,
    })?)
}

#[test]
fn dispatch_below_reserve_exits_3_run_admission_refused() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 2, admission_refused)?;

    let json_output = run(eawf(
        &home,
        repo.path(),
        &[
            "--json",
            "run",
            "dispatch",
            TASK,
            "--idempotency-key",
            "dispatch-1",
        ],
    ))?;
    assert_eq!(json_output.status.code(), Some(3), "{json_output:?}");
    let envelope: RefusalEnvelope = serde_json::from_value(document(&json_output)?)?;
    assert_eq!(envelope.exit, ExitCode::StateConflict);
    assert_eq!(envelope.operation, "run dispatch");
    let [error] = envelope.errors.as_slice() else {
        return Err(format!("not one error: {:?}", envelope.errors).into());
    };
    assert_eq!(error.code, ErrorCode::RunAdmissionRefused);
    assert_eq!(error.entity_ref.as_deref(), Some(RUN));

    let text_output = run(eawf(&home, repo.path(), &["run", "dispatch", TASK]))?;
    assert_eq!(text_output.status.code(), Some(3), "{text_output:?}");
    let stderr = String::from_utf8(text_output.stderr)?;
    assert!(
        stderr.contains(&format!("{RUN} waits for memory")),
        "{stderr}"
    );
    assert!(
        stderr.ends_with("exit_code: 3 (STATE_CONFLICT)\n"),
        "{stderr}"
    );
    assert!(text_output.stdout.is_empty());

    // Joined only once both runs answered as a served call would: a verb
    // that never connects leaves the thread waiting.
    let requests = hub.join().map_err(|_| "the hub thread panicked")??;
    let main_root = fs::canonicalize(repo.path())?;
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0]["method"], "runtime.task.dispatch");
    assert_eq!(
        requests[0]["params"],
        json!({"cwd": main_root, "task": TASK, "idempotency_key": "dispatch-1"})
    );
    let fresh = requests[1]["params"]["idempotency_key"]
        .as_str()
        .ok_or("no idempotency key")?;
    assert!(fresh.starts_with("run-dispatch-"), "{fresh}");
    Ok(())
}

#[test]
fn cancel_ends_cancelled() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 2, cancelled)?;

    let json_output = run(eawf(
        &home,
        repo.path(),
        &[
            "--json",
            "run",
            "cancel",
            RUN,
            "--idempotency-key",
            "cancel-1",
        ],
    ))?;
    assert_eq!(json_output.status.code(), Some(0), "{json_output:?}");
    let envelope = document(&json_output)?;
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(envelope["operation"], "run cancel", "{envelope}");
    let answer: RunControlAnswer = serde_json::from_value(envelope["result"].clone())?;
    assert_eq!(answer.status, RunStatus::Cancelled);
    assert_eq!(answer.run.as_str(), RUN);

    let text_output = run(eawf(&home, repo.path(), &["run", "cancel", RUN]))?;
    assert_eq!(text_output.status.code(), Some(0), "{text_output:?}");
    assert_eq!(
        String::from_utf8(text_output.stdout)?,
        format!("{RUN}  CANCELLED\n")
    );

    let requests = hub.join().map_err(|_| "the hub thread panicked")??;
    let main_root = fs::canonicalize(repo.path())?;
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0]["method"], "runtime.run.control.request");
    assert_eq!(
        requests[0]["params"],
        json!({
            "cwd": main_root,
            "run": RUN,
            "control": "cancel",
            "text": null,
            "idempotency_key": "cancel-1",
        })
    );
    Ok(())
}

/// The answer of `run show` for a Run whose worker crashed and printed two
/// lines, with control characters a hub would have removed.
fn crashed(_request: &Value) -> TestResult<Value> {
    Ok(serde_json::to_value(RouteProjection {
        route: "run.detail".to_owned(),
        cursor: "0".to_owned(),
        rows: vec![ProjectionRow {
            key: RUN.to_owned(),
            urn: None,
            collection: "run".to_owned(),
            revision: 2,
            status: TruthField::status(Some("FAILED"), None, 2),
            title: None,
            parent_key: None,
            assignee_ref: None,
            suspension_reason: None,
            facts: BTreeMap::from([(
                ERROR_OUTPUT_FACT.to_owned(),
                "cannot start:\n  \u{1b}[31mno form\u{7}\r\u{9b}2K\u{202e}".to_owned(),
            )]),
        }],
    })?)
}

#[test]
fn show_prints_the_error_output_of_a_crashed_run_without_control_characters() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 1, crashed)?;

    let output = run(eawf(&home, repo.path(), &["run", "show", RUN]))?;

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "run  {RUN}  FAILED  \nerror output:\n  cannot start:\n    \u{fffd}[31mno form\u{fffd} \u{fffd}2K\u{fffd}\nusage: not reported\n"
        )
    );
    let requests = hub.join().map_err(|_| "the hub thread panicked")??;
    assert_eq!(requests[0]["params"]["key"], RUN, "{requests:?}");
    Ok(())
}

/// The run log of a repository as 0.1.0-dev.4 wrote it, with one finished
/// Run.
const EARLIER_LOG: &str = concat!(
    r#"{"seq":0,"prev":null,"at":"2026-11-30T09:00:00.000Z","kind":"segment.open","actor":"hub","repo":"ABC","data":{"stream":"run","segment":"2026-11","prev_segment_head":null,"format":2,"writer":{"version":"0.1.0-dev.4","instance":"default"}}}"#,
    "\n",
    r#"{"seq":1,"prev":null,"at":"2026-11-30T09:00:01.000Z","kind":"run.status","actor":"hub","repo":"ABC","data":{"run":"RUN-00000001","status":"RUNNING"}}"#,
    "\n",
    r#"{"seq":2,"prev":null,"at":"2026-11-30T09:05:00.000Z","kind":"usage","actor":"hub","repo":"ABC","data":{"run":"RUN-00000001","lane":"0","model":"claude-opus-5-5","input_tokens":10,"output_tokens":20,"cache_read_tokens":30,"cache_write_5m_tokens":0,"cache_write_1h_tokens":0,"cache_write_unclassed_tokens":0,"reasoning_tokens":0,"usage_source":"provider_receipt","is_cumulative":false,"quality":"measured"}}"#,
    "\n",
    r#"{"seq":3,"prev":null,"at":"2026-11-30T09:05:01.000Z","kind":"run.status","actor":"hub","repo":"ABC","data":{"run":"RUN-00000001","status":"COMPLETED"}}"#,
    "\n",
);

#[test]
fn show_adds_activity_to_the_unchanged_fields_of_a_run_an_earlier_release_recorded() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let log = Repo {
        main_root: repo.path().to_path_buf(),
        class: Class::Managed,
    }
    .runtime_path(RuntimeKind::Log);
    fs::create_dir_all(&log)?;
    fs::write(log.join("run-2026-11.jsonl"), EARLIER_LOG)?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 3, crashed)?;

    let shown = run(eawf(&home, repo.path(), &["--json", "run", "show", RUN]))?;
    assert_eq!(shown.status.code(), Some(0), "{shown:?}");
    let mut shown = document(&shown)?;
    assert_eq!(shown["operation"], "run show");
    let activity = shown["result"]
        .as_object_mut()
        .and_then(|result| result.remove("activity"))
        .ok_or("no activity")?;
    assert_eq!(activity["usage"]["total_tokens"], 60, "{activity}");
    // Without the added object the result is the hub's answer.
    assert_eq!(shown["result"], crashed(&Value::Null)?);

    let text = run(eawf(&home, repo.path(), &["run", "show", RUN]))?;
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let text = String::from_utf8(text.stdout)?;
    assert!(
        text.starts_with(&format!("run  {RUN}  FAILED  \nerror output:\n"))
            && text.ends_with("\nusage: in 10, cached 30, out 20, total 60 tokens; turns 1\n"),
        "{text}"
    );

    let listed = run(eawf(&home, repo.path(), &["--json", "run", "list"]))?;
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    assert_eq!(document(&listed)?["result"], crashed(&Value::Null)?);

    let requests = hub.join().map_err(|_| "the hub thread panicked")??;
    assert_eq!(requests[0], requests[1], "both modes ask the hub the same");
    Ok(())
}

/// The refusal of a key no Run holds.
fn unknown(_request: &Value) -> TestResult<Value> {
    let error = DomainError {
        code: ErrorCode::IdentityNotFound,
        message: format!("no run {RUN}"),
        entity_ref: Some(RUN.to_owned()),
        guard: None,
        remediation: String::new(),
    };
    Ok(json!({"status": "refused", "operation": "projection.read", "errors": [error]}))
}

#[test]
fn show_of_an_unknown_run_exits_1_and_prints_no_activity() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 2, unknown)?;

    let json_output = run(eawf(&home, repo.path(), &["--json", "run", "show", RUN]))?;
    assert_eq!(json_output.status.code(), Some(1), "{json_output:?}");
    let envelope: RefusalEnvelope = serde_json::from_value(document(&json_output)?)?;
    assert_eq!(envelope.errors[0].code, ErrorCode::IdentityNotFound);

    let text = run(eawf(&home, repo.path(), &["run", "show", RUN]))?;
    assert_eq!(text.status.code(), Some(1), "{text:?}");
    assert!(text.stdout.is_empty(), "{text:?}");
    hub.join().map_err(|_| "the hub thread panicked")??;
    Ok(())
}

#[test]
fn show_and_report_refuse_an_unreadable_log_alike() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let log = Repo {
        main_root: repo.path().to_path_buf(),
        class: Class::Managed,
    }
    .runtime_path(RuntimeKind::Log);
    fs::create_dir_all(&log)?;
    fs::write(log.join("state.jsonl"), "{}\n")?;
    fs::write(log.join("run-2026-11.jsonl"), "{}\n")?;
    let home = TestHome::new()?;
    let mut refused = Vec::new();
    for verb in ["report", "show"] {
        let output = run(eawf(&home, repo.path(), &["--json", "run", verb, RUN]))?;
        let envelope: RefusalEnvelope = serde_json::from_value(document(&output)?)?;
        refused.push((
            output.status.code(),
            envelope.errors[0].code,
            envelope.errors[0].remediation.clone(),
        ));
    }
    assert_eq!(refused[0], refused[1]);
    assert_ne!(refused[0].0, Some(0));
    Ok(())
}

#[test]
fn dispatch_refuses_a_malformed_task_key_before_any_call() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;

    let output = run(eawf(
        &home,
        repo.path(),
        &["--json", "run", "dispatch", "not-a-task"],
    ))?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: RefusalEnvelope = serde_json::from_value(document(&output)?)?;
    assert_eq!(envelope.exit, ExitCode::UserError);
    assert_eq!(envelope.errors[0].code, ErrorCode::UsageError);
    assert_eq!(envelope.errors[0].entity_ref.as_deref(), Some("not-a-task"));
    Ok(())
}

/// A report with one met criterion, one changed path and one follow-up.
fn agent_report(summary: &str) -> TestResult<AgentReport> {
    Ok(AgentReport {
        verdict: Verdict::PassWithFollowups,
        criteria: vec![CriterionReport {
            id: "c1".parse()?,
            outcome: Outcome::Met,
            evidence_refs: vec!["just test -p abc exits 0".to_owned()],
        }],
        changed_paths: vec!["src/lib.rs".parse()?],
        artifacts: Vec::new(),
        followups: vec!["cover the error path".to_owned()],
        summary: summary.to_owned(),
        question_set: None,
    })
}

/// Writes one `run.report` record per entry of `reports` into the log of
/// the managed repository `root` through the store's log writer, which the
/// hub's writer task appends through when a worker reports.
fn write_reports(root: &Path, reports: &[(&str, &AgentReport)]) -> TestResult {
    let repo = Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    };
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test")?,
    };
    let mut log = Log::open(&repo, "ABC".parse()?, writer, |_| {})?;
    for (run, report) in reports {
        log.append(NewRecord {
            actor: "hub".to_owned(),
            body: Body::RunReport(Box::new(RunReport {
                run: run.parse()?,
                report: (*report).clone(),
            })),
        })?;
    }
    Ok(())
}

#[test]
fn report_prints_the_agent_report() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let report = agent_report("Added the parser.")?;
    let other = agent_report("Another Run's work.")?;
    write_reports(repo.path(), &[(RUN, &report), ("RUN-00000002", &other)])?;

    let json_output = run(eawf(&home, repo.path(), &["--json", "run", "report", RUN]))?;
    assert_eq!(json_output.status.code(), Some(0), "{json_output:?}");
    let envelope = document(&json_output)?;
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(envelope["operation"], "run report", "{envelope}");
    let printed: AgentReport = serde_json::from_value(envelope["result"].clone())?;
    assert_eq!(printed, report);
    assert_eq!(envelope["result"], serde_json::to_value(&report)?);

    let text_output = run(eawf(&home, repo.path(), &["run", "report", RUN]))?;
    assert_eq!(text_output.status.code(), Some(0), "{text_output:?}");
    assert_eq!(
        String::from_utf8(text_output.stdout)?,
        "verdict: pass-with-followups\n\
         summary: Added the parser.\n\
         criterion c1  met  just test -p abc exits 0\n\
         changed: src/lib.rs\n\
         followup: cover the error path\n"
    );
    Ok(())
}

#[test]
fn report_keeps_each_value_of_the_worker_on_its_line_and_visible() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    // Each value tries to start a line of its own, and to hide text.
    let forged = |name: &str| format!("{name}\nverdict: pass\r\u{1b}[2K\u{202e}");
    let mut report = agent_report(&forged("summary"))?;
    report.criteria[0].evidence_refs = vec![forged("first"), forged("second")];
    report.changed_paths = vec![forged("path").parse()?];
    report.artifacts = vec![Artifact {
        path: forged("artifact").parse()?,
        kind: ArtifactKind::Report,
        sha256: "a".repeat(64),
    }];
    report.followups = vec![forged("followup")];
    // Only a blocked report asks questions.
    report.verdict = Verdict::Blocked;
    report.question_set = Some(serde_json::from_value(json!({
        "key": "QSET-0001",
        "revision": 1,
        "title": forged("title"),
        "scope_ref": "eawf://ABC/task/ABC-0001",
        "asked_by": {"principal": "worker", "run": RUN},
        "questions": ["ACT-0001"],
        "bulk": {"all_recommended": false},
    }))?);
    write_reports(repo.path(), &[(RUN, &report)])?;

    let output = run(eawf(&home, repo.path(), &["run", "report", RUN]))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let shown = |name: &str| format!("{name} verdict: pass \u{fffd}[2K\u{fffd}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "verdict: blocked\n\
             summary: {}\n\
             criterion c1  met  {}, {}\n\
             changed: {}\n\
             artifact: {} (report)\n\
             followup: {}\n\
             questions: QSET-0001 {}\n",
            shown("summary"),
            shown("first"),
            shown("second"),
            shown("path"),
            shown("artifact"),
            shown("followup"),
            shown("title")
        )
    );
    // The JSON result keeps the report as the worker sent it.
    let json = run(eawf(&home, repo.path(), &["--json", "run", "report", RUN]))?;
    assert_eq!(document(&json)?["result"], serde_json::to_value(&report)?);
    Ok(())
}

#[test]
fn report_refuses_a_run_without_a_report() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    let other = agent_report("Another Run's work.")?;
    write_reports(repo.path(), &[("RUN-00000002", &other)])?;

    let output = run(eawf(&home, repo.path(), &["--json", "run", "report", RUN]))?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: RefusalEnvelope = serde_json::from_value(document(&output)?)?;
    assert_eq!(envelope.errors[0].code, ErrorCode::IdentityNotFound);
    assert_eq!(envelope.errors[0].entity_ref.as_deref(), Some(RUN));

    // A repository whose log was never written holds no report either.
    let empty = TempDir::new()?;
    managed_repo(empty.path())?;
    let output = run(eawf(&home, empty.path(), &["--json", "run", "report", RUN]))?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope: RefusalEnvelope = serde_json::from_value(document(&output)?)?;
    assert_eq!(envelope.errors[0].code, ErrorCode::IdentityNotFound);
    Ok(())
}

/// Returns the number of files under the blobs folder of `root`.
fn blob_count(root: &Path) -> TestResult<usize> {
    let repo = Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    };
    let dir = repo.runtime_path(RuntimeKind::Blobs);
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut count = 0;
    for shard in fs::read_dir(dir)? {
        count += fs::read_dir(shard?.path())?.count();
    }
    Ok(count)
}

#[test]
fn report_over_the_run_line_cap_and_over_the_blob_cap_round_trips() -> TestResult {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    let home = TestHome::new()?;
    // Over the 4 KiB cap of a run-stream line, under the 256 KiB state
    // body cap: the record stays inline.
    let large = agent_report(&"The parser reads every form. ".repeat(200))?;
    write_reports(repo.path(), &[(RUN, &large)])?;
    assert_eq!(blob_count(repo.path())?, 0);
    let output = run(eawf(&home, repo.path(), &["--json", "run", "report", RUN]))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let printed: AgentReport = serde_json::from_value(document(&output)?["result"].clone())?;
    assert_eq!(printed, large);

    // Over the state body cap: the log moves the body to a blob.
    let huge = agent_report(&"The lexer keeps every span. ".repeat(10_000))?;
    write_reports(repo.path(), &[("RUN-00000002", &huge)])?;
    assert_eq!(blob_count(repo.path())?, 1);
    let output = run(eawf(
        &home,
        repo.path(),
        &["--json", "run", "report", "RUN-00000002"],
    ))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let printed: AgentReport = serde_json::from_value(document(&output)?["result"].clone())?;
    assert_eq!(printed, huge);

    let text = run(eawf(&home, repo.path(), &["run", "report", "RUN-00000002"]))?;
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    assert!(
        String::from_utf8(text.stdout)?
            .starts_with("verdict: pass-with-followups\nsummary: The lexer")
    );
    Ok(())
}
