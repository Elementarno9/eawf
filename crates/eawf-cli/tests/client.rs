//! The hub client against an in-test hub on a temporary Unix socket: the
//! output envelope and error format, the protocol and supervision failures,
//! and the typed decode of each operation's result.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use eawf_cli::client::{self, Client, ClientError};
use eawf_cli::decode::{self, Answer, DecodeError, Reply};
use eawf_cli::output::{self, Mode};
use eawf_layout::{Endpoint, Repo};
use eawf_model::error::{ExitCode, RefusalEnvelope};
use eawf_model::job::{JobFolderError, JobKind};
use eawf_model::operations::{OPERATIONS, Operation};
use eawf_model::protocol::{HubState, PingResult};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A test or test step that stops at the first failure.
type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// What the in-test hub sends for one request frame: a line, or `None` to
/// close the connection without answering.
type Script = Box<dyn Fn(&Value) -> Option<String> + Send>;

/// A hub stand-in that serves one connection on a temporary socket and
/// records every request frame it reads.
struct FakeHub {
    _dir: TempDir,
    endpoint: Endpoint,
    requests: Arc<Mutex<Vec<Value>>>,
    thread: Option<JoinHandle<TestResult>>,
}

impl FakeHub {
    fn serve(script: Script) -> TestResult<Self> {
        let dir = TempDir::new()?;
        let path = dir.path().join("hub.sock");
        let listener = UnixListener::bind(&path)?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let thread = std::thread::spawn(move || -> TestResult {
            let (stream, _) = listener.accept()?;
            let mut writer = stream.try_clone()?;
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let request: Value = serde_json::from_str(&line)?;
                seen.lock()
                    .map_err(|_| "request list poisoned")?
                    .push(request.clone());
                match script(&request) {
                    Some(answer) => writeln!(writer, "{answer}")?,
                    None => break,
                }
            }
            Ok(())
        });
        Ok(Self {
            _dir: dir,
            endpoint: Endpoint::Socket(path),
            requests,
            thread: Some(thread),
        })
    }

    /// Waits for the connection to end and returns the methods received.
    fn methods(mut self) -> TestResult<Vec<String>> {
        if let Some(thread) = self.thread.take() {
            thread.join().map_err(|_| "the hub thread panicked")??;
        }
        let requests = self.requests.lock().map_err(|_| "request list poisoned")?;
        Ok(requests
            .iter()
            .map(|request| request["method"].as_str().unwrap_or_default().to_owned())
            .collect())
    }
}

fn result(request: &Value, result: Value) -> Option<String> {
    Some(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string())
}

fn rpc_error(request: &Value, error: Value) -> Option<String> {
    Some(json!({"jsonrpc": "2.0", "id": request["id"], "error": error}).to_string())
}

fn ping(protocol: &str) -> Value {
    json!({"protocol": protocol, "state": "ready"})
}

/// A hub that speaks protocol 1.0 and answers every other operation with
/// `answer`.
fn hub_answering(
    answer: impl Fn(&Value) -> Option<String> + Send + 'static,
) -> TestResult<FakeHub> {
    FakeHub::serve(Box::new(move |request| {
        if request["method"] == "daemon.ping" {
            result(request, ping("1.0"))
        } else {
            answer(request)
        }
    }))
}

fn refused(errors: Value) -> Value {
    json!({"status": "refused", "operation": "projection.read", "errors": errors})
}

fn milestone_missing() -> Value {
    refused(json!([{
        "code": "identity_not_found",
        "message": "MLS-0099 does not exist",
        "entity_ref": "MLS-0099",
        "guard": null,
        "remediation": "run eawf milestone list",
    }]))
}

/// What one verb run printed and the status it exits with.
struct Printed {
    exit: ExitCode,
    stdout: String,
    stderr: String,
}

/// Runs one verb as a verb runs it: connect, send one operation, print.
fn run(
    endpoint: &Endpoint,
    command: &str,
    operation: &str,
    params: &Value,
    mode: Mode,
) -> TestResult<Printed> {
    let outcome = Client::connect(endpoint).and_then(|mut client| client.call(operation, params));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let exit = output::emit(
        command,
        mode,
        outcome,
        |answer, out| writeln!(out, "{answer:?}"),
        &mut stdout,
        &mut stderr,
    )?;
    Ok(Printed {
        exit,
        stdout: String::from_utf8(stdout)?,
        stderr: String::from_utf8(stderr)?,
    })
}

fn milestone_show(endpoint: &Endpoint, mode: Mode) -> TestResult<Printed> {
    run(
        endpoint,
        "milestone show",
        "projection.read",
        &json!({"route": "milestone", "key": "MLS-0099"}),
        mode,
    )
}

/// Parses stdout as exactly one JSON document.
fn document(stdout: &str) -> TestResult<Value> {
    Ok(serde_json::from_str(stdout)?)
}

fn operation(name: &str) -> TestResult<&'static Operation> {
    Ok(client::operation(name).ok_or("not an operation of the index")?)
}

#[test]
fn error_format_refused_read_with_json_prints_one_document_on_stdout() -> TestResult {
    let hub = hub_answering(|request| result(request, milestone_missing()))?;
    let printed = milestone_show(&hub.endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::UserError);
    assert_eq!(printed.exit.code(), 1);
    assert_eq!(printed.stderr, "");
    let document = document(&printed.stdout)?;
    assert_eq!(document["status"], "refused");
    assert_eq!(document["operation"], "milestone show");
    assert_eq!(document["exit_code"], 1);
    assert_eq!(document["exit_name"], "USER_ERROR");
    assert_eq!(document["errors"][0]["code"], "identity_not_found");
    assert_eq!(document["correlation_id"], "2");
    let envelope: RefusalEnvelope = serde_json::from_value(document)?;
    assert_eq!(envelope.errors.len(), 1);
    assert_eq!(hub.methods()?, ["daemon.ping", "projection.read"]);
    Ok(())
}

#[test]
fn error_format_refused_read_in_text_prints_three_lines_on_stderr() -> TestResult {
    let hub = hub_answering(|request| result(request, milestone_missing()))?;
    let printed = milestone_show(&hub.endpoint, Mode::Text)?;
    assert_eq!(printed.exit, ExitCode::UserError);
    assert_eq!(printed.stdout, "");
    assert_eq!(
        printed.stderr,
        "error: MLS-0099 does not exist\nhint: run eawf milestone list\nexit_code: 1 (USER_ERROR)\n"
    );
    Ok(())
}

#[test]
fn error_format_omits_the_hint_when_remediation_is_empty() -> TestResult {
    let hub = hub_answering(|request| {
        result(
            request,
            refused(json!([{
                "code": "job_action_refused",
                "message": "job.control retry on JOB-0007: retry applies only to a failed job",
                "entity_ref": "JOB-0007",
                "guard": null,
                "remediation": "",
            }])),
        )
    })?;
    let printed = run(
        &hub.endpoint,
        "research retry",
        "job.control",
        &json!({"job": "JOB-0007", "action": "retry", "idempotency_key": "k"}),
        Mode::Text,
    )?;
    assert_eq!(printed.exit, ExitCode::StateConflict);
    assert_eq!(
        printed.stderr,
        "error: job.control retry on JOB-0007: retry applies only to a failed job\n\
         exit_code: 3 (STATE_CONFLICT)\n"
    );
    Ok(())
}

#[test]
fn error_format_success_prints_the_ok_envelope_or_the_verb_rendering() -> TestResult {
    let answer = json!({"job": "JOB-0007", "status": "running", "round": 3, "replayed": false});
    let served = answer.clone();
    let hub = hub_answering(move |request| result(request, served.clone()))?;
    let params = json!({"job": "JOB-0007", "action": "deepen", "idempotency_key": "k"});
    let printed = run(
        &hub.endpoint,
        "research deepen",
        "job.control",
        &params,
        Mode::Json,
    )?;
    assert_eq!(printed.exit, ExitCode::Ok);
    assert_eq!(printed.stderr, "");
    assert_eq!(
        document(&printed.stdout)?,
        json!({"status": "ok", "operation": "research deepen", "result": answer})
    );
    // Keys sorted at every level, indented by 2.
    assert!(printed.stdout.starts_with("{\n  \"operation\": "));

    let served = answer.clone();
    let hub = hub_answering(move |request| result(request, served.clone()))?;
    let printed = run(
        &hub.endpoint,
        "research deepen",
        "job.control",
        &params,
        Mode::Text,
    )?;
    assert_eq!(printed.exit, ExitCode::Ok);
    assert!(printed.stdout.starts_with("JobControl("));
    assert_eq!(printed.stderr, "");
    Ok(())
}

/// A hub that writes one error frame with a `null` id as soon as a client
/// connects and then closes the connection, unread.
fn hub_refusing(code: i64, message: &'static str) -> TestResult<(TempDir, Endpoint)> {
    let dir = TempDir::new()?;
    let path = dir.path().join("hub.sock");
    let listener = UnixListener::bind(&path)?;
    std::thread::spawn(move || -> TestResult {
        let (mut stream, _) = listener.accept()?;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": code, "message": message, "data": null},
        });
        writeln!(stream, "{frame}")?;
        Ok(())
    });
    Ok((dir, Endpoint::Socket(path)))
}

#[test]
fn protocol_mismatch_hub_of_another_user_exits_4_naming_the_refused_user() -> TestResult {
    let message = "unauthorized: peer uid 1001 is not the hub owner uid 1000";
    let (_dir, endpoint) = hub_refusing(-32000, message)?;
    let printed = milestone_show(&endpoint, Mode::Text)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    assert_eq!(printed.stdout, "");
    assert_eq!(
        printed.stderr,
        format!("error: cannot attach to the hub: {message}\nexit_code: 4 (DAEMON_UNREACHABLE)\n")
    );

    let (_dir, endpoint) = hub_refusing(-32000, message)?;
    let printed = milestone_show(&endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    let document = document(&printed.stdout)?;
    assert_eq!(document["exit_name"], "DAEMON_UNREACHABLE");
    assert_eq!(document["errors"], json!([]));
    assert_eq!(document["correlation_id"], Value::Null);
    Ok(())
}

#[test]
fn error_format_oversized_frame_refusal_exits_internal() -> TestResult {
    let message = "invalid request: frame longer than 16777216 bytes";
    let (_dir, endpoint) = hub_refusing(-32600, message)?;
    let printed = milestone_show(&endpoint, Mode::Text)?;
    assert_eq!(printed.exit, ExitCode::InternalError);
    assert_eq!(
        printed.stderr,
        format!(
            "error: hub answered JSON-RPC error -32600: {message}\nexit_code: 5 (INTERNAL_ERROR)\n"
        )
    );
    Ok(())
}

#[test]
fn error_format_validation_error_code_is_no_refusal() -> TestResult {
    // Domain refusals are results; an error frame never carries them.
    let hub = hub_answering(|request| {
        rpc_error(
            request,
            json!({"code": -32002, "message": "validation failed", "data": {"errors": [{
                "code": "schema_validation_failed",
                "message": "m",
                "entity_ref": null,
                "guard": null,
                "remediation": "",
            }]}}),
        )
    })?;
    let printed = milestone_show(&hub.endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::InternalError);
    assert_eq!(document(&printed.stdout)?["errors"], json!([]));
    Ok(())
}

#[test]
fn error_format_other_rpc_error_exits_internal_with_no_refusal() -> TestResult {
    let answer = |request: &Value| {
        rpc_error(
            request,
            json!({"code": -32603, "message": "boom", "data": null}),
        )
    };
    let hub = hub_answering(answer)?;
    let printed = milestone_show(&hub.endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::InternalError);
    let document = document(&printed.stdout)?;
    assert_eq!(document["exit_name"], "INTERNAL_ERROR");
    assert_eq!(document["errors"], json!([]));

    let hub = hub_answering(answer)?;
    let printed = milestone_show(&hub.endpoint, Mode::Text)?;
    assert_eq!(printed.stdout, "");
    assert_eq!(
        printed.stderr,
        "error: hub answered JSON-RPC error -32603: boom\nexit_code: 5 (INTERNAL_ERROR)\n"
    );
    Ok(())
}

#[test]
fn protocol_mismatch_exits_4_with_restart_hint() -> TestResult {
    let mismatched = || FakeHub::serve(Box::new(|request| result(request, ping("2.0"))));

    let hub = mismatched()?;
    let printed = milestone_show(&hub.endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    assert_eq!(printed.exit.code(), 4);
    let document = document(&printed.stdout)?;
    assert_eq!(document["errors"][0]["code"], "hub_protocol_mismatch");
    assert_eq!(
        document["errors"][0]["message"],
        "hub speaks 2, this eawf 1"
    );
    assert_eq!(document["errors"][0]["remediation"], "run eawf hub restart");
    assert_eq!(document["correlation_id"], "1");
    // Nothing but the ping reaches a hub of another major.
    assert_eq!(hub.methods()?, ["daemon.ping"]);

    let hub = mismatched()?;
    let printed = milestone_show(&hub.endpoint, Mode::Text)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    assert_eq!(printed.stdout, "");
    assert_eq!(
        printed.stderr,
        "error: hub speaks 2, this eawf 1\nhint: run eawf hub restart\n\
         exit_code: 4 (DAEMON_UNREACHABLE)\n"
    );
    Ok(())
}

#[test]
fn protocol_mismatch_spares_a_higher_minor_of_the_same_major() -> TestResult {
    let hub = FakeHub::serve(Box::new(|request| {
        if request["method"] == "daemon.ping" {
            result(request, ping("1.9"))
        } else {
            result(request, json!({"opaque": true}))
        }
    }))?;
    let printed = run(
        &hub.endpoint,
        "doctor",
        "doctor.apply_repair",
        &json!({}),
        Mode::Json,
    )?;
    assert_eq!(printed.exit, ExitCode::Ok);
    assert_eq!(
        document(&printed.stdout)?["result"],
        json!({"opaque": true})
    );
    Ok(())
}

#[test]
fn protocol_mismatch_without_hub_or_supervisor_exits_4_with_install_hint() -> TestResult {
    let dir = TempDir::new()?;
    let missing: PathBuf = dir.path().join("hub.sock");
    let endpoint = Endpoint::Socket(missing.clone());

    let printed = milestone_show(&endpoint, Mode::Text)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    assert_eq!(printed.stdout, "");
    assert!(
        printed.stderr.contains("eawf hub install"),
        "{}",
        printed.stderr
    );
    assert!(
        printed
            .stderr
            .ends_with("exit_code: 4 (DAEMON_UNREACHABLE)\n")
    );
    // The client starts nothing: no hub came up to bind the socket.
    assert!(!missing.exists());

    let printed = milestone_show(&endpoint, Mode::Json)?;
    let document = document(&printed.stdout)?;
    assert_eq!(document["errors"][0]["code"], "hub_unsupervised");
    assert_eq!(document["errors"][0]["remediation"], "run eawf hub install");
    assert_eq!(document["correlation_id"], Value::Null);
    assert_eq!(printed.stderr, "");

    // A socket file nobody listens on is no supervisor either.
    drop(UnixListener::bind(&missing)?);
    let error = Client::connect(&endpoint).unwrap_err();
    assert!(matches!(error, ClientError::Unsupervised(_)), "{error:?}");
    Ok(())
}

#[test]
fn protocol_mismatch_hub_closing_before_it_answers_is_unreachable() -> TestResult {
    let hub = FakeHub::serve(Box::new(|_| None))?;
    let printed = milestone_show(&hub.endpoint, Mode::Json)?;
    assert_eq!(printed.exit, ExitCode::DaemonUnreachable);
    let document = document(&printed.stdout)?;
    assert_eq!(document["errors"][0]["code"], "hub_unreachable");
    assert_eq!(document["errors"][0]["remediation"], "run eawf hub status");
    Ok(())
}

#[test]
fn protocol_mismatch_ping_that_is_not_a_ping_result_is_refused() -> TestResult {
    for protocol in ["one", "1", "+1.0", "1.0.0", "1.", ".0", ""] {
        let hub = FakeHub::serve(Box::new(move |request| result(request, ping(protocol))))?;
        let error = Client::connect(&hub.endpoint).unwrap_err();
        assert!(
            matches!(
                &error,
                ClientError::Decode { id: 1, source: DecodeError::Protocol(refused) } if refused == protocol
            ),
            "{protocol:?} gave {error:?}"
        );
    }
    for answer in [
        json!({"protocol": "1.0", "state": "ready", "version": "0.1.0"}),
        json!({"protocol": "1.0", "state": "busy"}),
    ] {
        let served = answer.clone();
        let hub = FakeHub::serve(Box::new(move |request| result(request, served.clone())))?;
        let error = Client::connect(&hub.endpoint).unwrap_err();
        assert!(
            matches!(
                error,
                ClientError::Decode {
                    id: 1,
                    source: DecodeError::Shape {
                        result_type: "PingResult",
                        ..
                    }
                }
            ),
            "{answer} gave {error:?}"
        );
    }
    Ok(())
}

#[test]
fn client_decode_table_equals_the_operation_index() -> TestResult {
    let index: BTreeSet<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
    assert_eq!(index.len(), OPERATIONS.len());
    assert_eq!(index.len(), 81);
    for name in &index {
        assert_eq!(
            client::operation(name).map(|operation| operation.name),
            Some(*name)
        );
    }
    for outside in [
        "",
        "daemon",
        "daemon.ping ",
        "DAEMON.PING",
        "milestone.show",
        "daemon.replay_wal",
    ] {
        assert!(client::operation(outside).is_none(), "{outside:?} resolved");
    }

    // A result that is no type at all: a typed operation refuses it naming
    // its own result type, an untyped one keeps it as sent.
    let mut typed = BTreeSet::new();
    for operation in &OPERATIONS {
        let sample = json!({"opaque": operation.name});
        match decode::decode(operation, sample.clone()) {
            Err(DecodeError::Shape { result_type, .. }) => {
                assert_eq!(result_type, operation.result_type);
                typed.insert(result_type);
            }
            outcome => assert!(
                matches!(&outcome, Ok(Reply::Ok(Answer::Untyped(value))) if *value == sample),
                "{} gave {outcome:?}",
                operation.name
            ),
        }
        let refusal = decode::decode(operation, milestone_missing())?;
        assert!(matches!(refusal, Reply::Refused(errors) if errors.len() == 1));
    }
    assert_eq!(
        typed,
        BTreeSet::from([
            "ConfigProposeAnswer",
            "DomainEnvelope",
            "EntityListResult",
            "EntityShowResult",
            "HubDrainAnswer",
            "JobControlAnswer",
            "JobStartAnswer",
            "PingResult",
            "QuestionView",
            "RecordEvidenceAnswer",
            "ReleaseView",
            "RepoEntry",
            "RepoHandoverAnswer",
            "RepoInitAnswer",
            "RepoPruneAnswer",
            "RepoRemoveAnswer",
            "RouteProjection",
            "ShutdownResult",
            "StatusResult",
            "StoreUpgradeAnswer",
            "SubscribeAck",
            "WorkspaceResult",
        ])
    );

    let research = format!("{}2026-12-19-parser-choice/", Repo::RESEARCH_DIR_REL);
    for (name, sample) in [
        ("daemon.ping", ping("1.3")),
        ("job.start", job_start("research", &research)),
        (
            "job.control",
            json!({"job": "JOB-0007", "status": "running", "round": 1, "replayed": false}),
        ),
    ] {
        let decoded = decode::decode(operation(name)?, sample.clone())?;
        assert!(matches!(&decoded, Reply::Ok(answer) if !matches!(answer, Answer::Untyped(_))));
        if let Reply::Ok(answer) = decoded {
            assert_eq!(serde_json::to_value(&answer)?, sample, "{name}");
        }
    }
    assert_eq!(
        decode::decode(operation("daemon.ping")?, ping("1.3"))?,
        Reply::Ok(Answer::Ping(PingResult {
            protocol: "1.3".to_owned(),
            state: HubState::Ready,
            executable: None,
        }))
    );
    Ok(())
}

#[test]
fn client_decode_refuses_an_operation_outside_the_index_without_sending() -> TestResult {
    let hub = hub_answering(|request| result(request, json!({})))?;
    let printed = run(
        &hub.endpoint,
        "milestone show",
        "milestone.show",
        &json!({}),
        Mode::Json,
    )?;
    assert_eq!(printed.exit, ExitCode::InternalError);
    assert_eq!(hub.methods()?, ["daemon.ping"]);

    let hub = hub_answering(|request| result(request, json!({})))?;
    let mut client = Client::connect(&hub.endpoint)?;
    let error = client.call("milestone.show", &json!({})).unwrap_err();
    assert!(matches!(&error, ClientError::UnknownOperation(name) if name == "milestone.show"));
    drop(client);
    assert_eq!(hub.methods()?, ["daemon.ping"]);
    Ok(())
}

fn job_start(kind: &str, folder: &str) -> Value {
    json!({
        "job": "JOB-0007",
        "kind": kind,
        "status": "queued",
        "folder": folder,
        "question": null,
        "replayed": false,
    })
}

#[test]
fn client_decode_job_start_folder_follows_its_kind_root() -> TestResult {
    let research = Repo::RESEARCH_DIR_REL;
    let spikes = Repo::SPIKES_DIR_REL;
    let start = operation("job.start")?;
    for (kind, root) in [
        ("research", research),
        ("mockup", research),
        ("spike", spikes),
    ] {
        let folder = format!("{root}2026-12-19-parser/");
        let decoded = decode::decode(start, job_start(kind, &folder))?;
        assert!(
            matches!(&decoded, Reply::Ok(Answer::JobStart(answer)) if answer.folder == folder),
            "{kind} {folder} gave {decoded:?}"
        );
    }
    for (kind, job_kind, root, folder_root) in [
        ("research", JobKind::Research, research, spikes),
        ("mockup", JobKind::Mockup, research, spikes),
        ("spike", JobKind::Spike, spikes, research),
    ] {
        let folder = format!("{folder_root}2026-12-19-parser/");
        let expected = JobFolderError {
            kind: job_kind,
            root: root.to_owned(),
            folder: folder.clone(),
        };
        let error = decode::decode(start, job_start(kind, &folder)).unwrap_err();
        assert!(
            matches!(&error, DecodeError::JobFolder(refused) if *refused == expected),
            "{kind} {folder} gave {error:?}"
        );
    }
    // A folder under the right root that is not <DATE>-<SLUG>/.
    let error = decode::decode(start, job_start("research", research)).unwrap_err();
    assert!(matches!(error, DecodeError::JobFolder(_)), "{error:?}");
    Ok(())
}

#[test]
fn client_decode_job_start_outside_its_root_fails_the_verb() -> TestResult {
    let folder = format!("{}2026-12-19-parser/", Repo::SPIKES_DIR_REL);
    let hub = hub_answering(move |request| result(request, job_start("research", &folder)))?;
    let printed = run(
        &hub.endpoint,
        "research",
        "job.start",
        &json!({"repo": "ABC", "skill": "research", "args": {}, "scope_ref": null, "web": null, "idempotency_key": "k"}),
        Mode::Text,
    )?;
    assert_eq!(printed.exit, ExitCode::InternalError);
    assert_eq!(printed.stdout, "");
    assert!(
        printed.stderr.contains("is not a research job folder"),
        "{}",
        printed.stderr
    );
    Ok(())
}

#[test]
fn client_decode_result_that_is_not_its_type_is_refused() -> TestResult {
    let control = operation("job.control")?;
    let error = decode::decode(
        control,
        json!({"job": "JOB-0007", "status": "running", "round": 1, "replayed": false, "extra": 1}),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            DecodeError::Shape {
                result_type: "JobControlAnswer",
                ..
            }
        ),
        "{error:?}"
    );
    let error = decode::decode(control, json!({"job": "JOB-0007"})).unwrap_err();
    assert!(matches!(error, DecodeError::Shape { .. }), "{error:?}");
    Ok(())
}

#[test]
fn client_decode_refusal_with_no_error_or_a_foreign_field_is_refused() -> TestResult {
    let read = operation("projection.read")?;
    let error = decode::decode(read, refused(json!([]))).unwrap_err();
    assert!(matches!(error, DecodeError::EmptyRefusal), "{error:?}");
    let mut unnamed = milestone_missing();
    if let Some(object) = unnamed.as_object_mut() {
        object.remove("operation");
    }
    let error = decode::decode(read, unnamed).unwrap_err();
    assert!(matches!(error, DecodeError::Shape { .. }), "{error:?}");
    let mut refusal = milestone_missing();
    refusal["links"] = json!({});
    let error = decode::decode(read, refusal).unwrap_err();
    assert!(matches!(error, DecodeError::Shape { .. }), "{error:?}");
    let error = decode::decode(
        read,
        refused(json!([{"code": "no_such_code", "message": "m", "entity_ref": null, "guard": null, "remediation": ""}])),
    )
    .unwrap_err();
    assert!(matches!(error, DecodeError::Shape { .. }), "{error:?}");
    Ok(())
}

#[test]
fn client_decode_frame_that_is_not_the_response_is_refused() -> TestResult {
    let frames: [fn(&Value) -> Option<String>; 4] = [
        |_| Some(json!({"jsonrpc": "2.0", "id": 99, "result": {}}).to_string()),
        |request| {
            Some(
                json!({"jsonrpc": "2.0", "id": request["id"], "result": {}, "error": {"code": -32603, "message": "m"}})
                    .to_string(),
            )
        },
        |request| Some(json!({"jsonrpc": "1.0", "id": request["id"], "result": {}}).to_string()),
        |_| Some("not json".to_owned()),
    ];
    for frame in frames {
        let hub = hub_answering(frame)?;
        let mut client = Client::connect(&hub.endpoint)?;
        let error = client.call("projection.read", &json!({})).unwrap_err();
        assert!(matches!(error, ClientError::Frame(_)), "{error:?}");
        assert_eq!(error.correlation_id(), None);
    }
    // An error the hub could not tie to a request still ends the call.
    let hub = hub_answering(|_| {
        Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}).to_string())
    })?;
    let mut client = Client::connect(&hub.endpoint)?;
    let error = client.call("projection.read", &json!({})).unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::Rpc {
                id: None,
                code: -32700,
                ..
            }
        ),
        "{error:?}"
    );
    Ok(())
}
