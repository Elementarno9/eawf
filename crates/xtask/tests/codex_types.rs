//! The hub's Codex app-server types: regenerated from the committed schema
//! they match the committed file, they refuse what the schema does not
//! declare where the hub reads, and they keep every other field as raw
//! JSON. None of these tests runs a codex binary except the ignored one,
//! which certifies an installed codex against the committed subset.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;
use xtask::codex_types::{
    CODEX_VERSION, Error, METHODS, TYPES_FILE, generate, schema_dir, schema_files,
};

#[path = "../../eawf-hub/src/worker/codex/types.rs"]
#[expect(
    dead_code,
    reason = "the hub reads most of these types; the tests exercise a few"
)]
mod types;

use types::{
    AgentMessageThreadItem, CommandExecutionApprovalDecision,
    CommandExecutionRequestApprovalResponse, ExternalSandboxSandboxPolicy,
    ItemCompletedNotification, McpServerElicitationAction, McpServerElicitationRequestResponse,
    MessagePhase, NetworkAccess, RequestId, SandboxPolicy, ServerMessage, TextUserInput,
    ThreadItem, TurnCompletedNotification, TurnInterruptResponse, TurnStartParams, TurnStatus,
    UserInput,
};

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// A copy of the committed schema subset that a test may change.
fn schema_copy() -> Result<TempDir> {
    let source = schema_dir(workspace_root()?);
    let copy = TempDir::new()?;
    for file in schema_files() {
        let target = copy.path().join(file);
        fs::create_dir_all(target.parent().context("a schema file has a folder")?)?;
        fs::copy(source.join(file), target)?;
    }
    Ok(copy)
}

fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

/// Rewrites one schema file of `dir` with `change`.
fn edit(dir: &Path, file: &str, change: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
    let path = dir.join(file);
    let mut doc = read_json(&path)?;
    change(&mut doc)?;
    fs::write(path, serde_json::to_string_pretty(&doc)?)?;
    Ok(())
}

fn object(value: &mut Value) -> Result<&mut serde_json::Map<String, Value>> {
    value.as_object_mut().context("an object")
}

fn turn_completed() -> Value {
    json!({
        "threadId": "thr_1",
        "turn": {
            "id": "turn_1",
            "items": [],
            "status": "failed",
            "error": {"message": "401", "codexErrorInfo": "unauthorized"}
        }
    })
}

#[test]
fn codex_types_regenerate_the_committed_file_byte_for_byte() -> Result<()> {
    let root = workspace_root()?;
    let generated = generate(&schema_dir(root))?;
    let committed = fs::read_to_string(root.join(TYPES_FILE))?;
    assert!(
        generated == committed,
        "{TYPES_FILE} is stale; run `cargo xtask codex-types`"
    );
    Ok(())
}

#[test]
fn codex_types_change_when_a_read_type_gains_a_field() -> Result<()> {
    let root = workspace_root()?;
    let committed = fs::read_to_string(root.join(TYPES_FILE))?;
    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnSteerResponse.json", |doc| {
        object(&mut doc["properties"])?.insert("queued".to_owned(), json!({"type": "boolean"}));
        Ok(())
    })?;
    let generated = generate(copy.path())?;
    assert_ne!(generated, committed);
    assert!(generated.contains("pub queued: Option<serde_json::Value>,"));
    Ok(())
}

#[test]
fn codex_types_refuse_an_unknown_field_where_the_hub_reads() {
    let mut top = turn_completed();
    top["extra"] = json!(1);
    let mut nested = turn_completed();
    nested["turn"]["error"]["extra"] = json!(1);
    let mut variant = json!({
        "threadId": "thr_1",
        "turnId": "turn_1",
        "completedAtMs": 1,
        "item": {"type": "agentMessage", "id": "msg_1", "text": "done", "extra": 1}
    });
    assert!(serde_json::from_value::<TurnCompletedNotification>(top).is_err());
    assert!(serde_json::from_value::<TurnCompletedNotification>(nested).is_err());
    assert!(serde_json::from_value::<ItemCompletedNotification>(variant.clone()).is_err());
    variant["item"]["type"] = json!("bogus");
    assert!(serde_json::from_value::<ItemCompletedNotification>(variant).is_err());
    assert!(serde_json::from_value::<TurnInterruptResponse>(json!({"extra": 1})).is_err());
}

#[test]
fn codex_types_read_the_fields_the_hub_reads() -> Result<()> {
    let completed: TurnCompletedNotification = serde_json::from_value(turn_completed())?;
    assert_eq!(completed.turn.status, TurnStatus::Failed);
    let error = completed
        .turn
        .error
        .context("the turn failed with an error")?;
    assert_eq!(error.codex_error_info, Some(json!("unauthorized")));
    let item: ItemCompletedNotification = serde_json::from_value(json!({
        "threadId": "thr_1",
        "turnId": "turn_1",
        "completedAtMs": 1,
        "item": {"type": "agentMessage", "id": "msg_1", "text": "{}", "phase": "final_answer"}
    }))?;
    let ThreadItem::AgentMessage(message) = item.item else {
        bail!("an agent message parsed as another item");
    };
    assert_eq!(message.text, "{}");
    assert_eq!(message.phase, Some(MessagePhase::FinalAnswer));
    assert_eq!(
        serde_json::from_value::<TurnInterruptResponse>(json!({}))?,
        TurnInterruptResponse {}
    );
    Ok(())
}

#[test]
fn codex_types_keep_the_fields_the_hub_does_not_read_as_raw_json() -> Result<()> {
    let line = json!({
        "threadId": "thr_1",
        "turnId": "turn_1",
        "completedAtMs": 7,
        "item": {
            "type": "commandExecution",
            "id": "cmd_1",
            "command": "ls",
            "commandActions": [{"type": "unknown", "command": "ls"}],
            "cwd": "work",
            "status": "completed",
            "anything": {"the": ["hub", "forwards"]}
        }
    });
    let item: ItemCompletedNotification = serde_json::from_value(line.clone())?;
    assert_eq!(item.completed_at_ms, json!(7));
    let ThreadItem::CommandExecution(fields) = &item.item else {
        bail!("a command execution parsed as another item");
    };
    assert_eq!(
        fields.get("anything"),
        Some(&json!({"the": ["hub", "forwards"]}))
    );
    assert!(!fields.contains_key("type"));
    assert_eq!(serde_json::to_value(&item)?, line);
    let mut turn = turn_completed();
    turn["turn"]["items"] = json!([{"type": "plan", "id": "p", "text": "t"}]);
    let completed: TurnCompletedNotification = serde_json::from_value(turn.clone())?;
    assert_eq!(completed.turn.items, turn["turn"]["items"]);
    Ok(())
}

#[test]
fn codex_types_read_each_line_codex_writes() -> Result<()> {
    let parse = |line: Value| serde_json::from_value::<ServerMessage>(line);
    assert!(matches!(
        parse(json!({"id": 1, "method": "item/tool/call", "params": {}}))?,
        ServerMessage::Request(request) if request.id == RequestId::Integer(1)
    ));
    let notification = parse(json!({
        "method": "remoteControl/status/changed",
        "params": {"status": "disabled"},
        "emittedAtMs": 1_797_972_632_109_i64
    }))?;
    let ServerMessage::Notification(notification) = notification else {
        bail!("a notification parsed as another line");
    };
    assert_eq!(notification.method, "remoteControl/status/changed");
    assert_eq!(notification.emitted_at_ms, Some(1_797_972_632_109));
    assert_eq!(notification.params, json!({"status": "disabled"}));
    assert!(matches!(
        parse(json!({"id": "a", "result": null}))?,
        ServerMessage::Response(response) if response.id == RequestId::String("a".to_owned())
    ));
    assert!(matches!(
        parse(json!({"id": 2, "error": {"code": -32600, "message": "bad"}}))?,
        ServerMessage::Error(error) if error.error.code == -32600
    ));
    assert!(parse(json!({"id": 3, "result": {}, "error": {"code": 1, "message": "x"}})).is_err());
    assert!(parse(json!({"id": 4})).is_err());
    assert!(parse(json!({"method": "error"})).is_err());
    assert!(parse(json!({"jsonrpc": "2.0", "method": "error", "params": {}})).is_err());
    Ok(())
}

#[test]
fn codex_types_write_the_hub_requests_without_unset_fields() -> Result<()> {
    let params = TurnStartParams {
        thread_id: "thr_1".to_owned(),
        input: vec![UserInput::Text(Box::new(TextUserInput {
            text: "go".to_owned(),
            ..TextUserInput::default()
        }))],
        sandbox_policy: Some(SandboxPolicy::ExternalSandbox(Box::new(
            ExternalSandboxSandboxPolicy {
                network_access: Some(NetworkAccess::Enabled),
            },
        ))),
        output_schema: Some(json!({"type": "object"})),
        ..TurnStartParams::default()
    };
    assert_eq!(
        serde_json::to_value(&params)?,
        json!({
            "threadId": "thr_1",
            "input": [{"type": "text", "text": "go"}],
            "sandboxPolicy": {"type": "externalSandbox", "networkAccess": "enabled"},
            "outputSchema": {"type": "object"}
        })
    );
    let decline = McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Decline,
        content: None,
        meta: None,
    };
    assert_eq!(
        serde_json::to_value(&decline)?,
        json!({"action": "decline"})
    );
    let answer = CommandExecutionRequestApprovalResponse {
        decision: CommandExecutionApprovalDecision::Accept,
    };
    assert_eq!(
        serde_json::to_value(&answer)?,
        json!({"decision": "accept"})
    );
    let amended: CommandExecutionRequestApprovalResponse = serde_json::from_value(
        json!({"decision": {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["ls"]}}}),
    )?;
    assert_eq!(
        amended.decision,
        CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment(
            json!({"execpolicy_amendment": ["ls"]})
        )
    );
    let message = AgentMessageThreadItem {
        id: "msg_1".to_owned(),
        text: "done".to_owned(),
        ..AgentMessageThreadItem::default()
    };
    assert_eq!(
        serde_json::to_value(ThreadItem::AgentMessage(Box::new(message)))?,
        json!({"type": "agentMessage", "id": "msg_1", "text": "done"})
    );
    Ok(())
}

#[test]
fn codex_types_refuse_a_schema_folder_without_the_subset() -> Result<()> {
    let empty = TempDir::new()?;
    assert!(matches!(generate(empty.path()), Err(Error::Read { .. })));
    let copy = schema_copy()?;
    fs::write(copy.path().join("v2/TurnSteerResponse.json"), "{")?;
    assert!(matches!(generate(copy.path()), Err(Error::Parse { .. })));
    Ok(())
}

#[test]
fn codex_types_refuse_a_schema_that_no_longer_fits_the_manifest() -> Result<()> {
    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnStartResponse.json", |doc| {
        let definitions = object(&mut doc["definitions"])?;
        let status = definitions.remove("TurnStatus").context("TurnStatus")?;
        definitions.insert("TurnState".to_owned(), status);
        Ok(())
    })?;
    assert!(matches!(
        generate(copy.path()),
        Err(Error::Missing { name, .. }) if name == "TurnStatus"
    ));

    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnInterruptParams.json", |doc| {
        object(&mut doc["properties"])?.remove("turnId");
        Ok(())
    })?;
    assert!(matches!(
        generate(copy.path()),
        Err(Error::UnknownField { name, field }) if name == "TurnInterruptParams" && field == "turnId"
    ));

    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnCompletedNotification.json", |doc| {
        object(&mut doc["definitions"]["Turn"]["properties"])?
            .insert("queued".to_owned(), json!({"type": "boolean"}));
        Ok(())
    })?;
    assert!(matches!(
        generate(copy.path()),
        Err(Error::Conflict { name, file }) if name == "Turn" && file == "v2/TurnCompletedNotification.json"
    ));

    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnInterruptParams.json", |doc| {
        doc["properties"]["threadId"] = json!({"$ref": "#/definitions/ThreadHandle"});
        Ok(())
    })?;
    assert!(matches!(
        generate(copy.path()),
        Err(Error::Unlisted { name, target }) if name == "TurnInterruptParams" && target == "ThreadHandle"
    ));

    let copy = schema_copy()?;
    edit(copy.path(), "v2/TurnSteerResponse.json", |doc| {
        doc["properties"]["turnId"] = json!({"type": "object", "properties": {}});
        Ok(())
    })?;
    assert!(matches!(
        generate(copy.path()),
        Err(Error::Unsupported { name, .. }) if name == "TurnSteerResponse.turnId"
    ));
    Ok(())
}

/// What differs between two schema files: the root outside its
/// definitions, and each definition added, removed or changed.
fn differences(file: &str, committed: &Value, installed: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let strip = |doc: &Value| {
        let mut doc = doc.clone();
        if let Some(root) = doc.as_object_mut() {
            root.remove("definitions");
        }
        doc
    };
    if strip(committed) != strip(installed) {
        found.push(format!("{file}: the root differs"));
    }
    let names = |doc: &Value| -> BTreeSet<String> {
        doc.get("definitions")
            .and_then(Value::as_object)
            .map(|definitions| definitions.keys().cloned().collect())
            .unwrap_or_default()
    };
    for name in names(committed).union(&names(installed)) {
        match (
            committed["definitions"].get(name),
            installed["definitions"].get(name),
        ) {
            (Some(_), None) => found.push(format!("{file}: {name} removed")),
            (None, Some(_)) => found.push(format!("{file}: {name} added")),
            (Some(a), Some(b)) if a != b => found.push(format!("{file}: {name} changed")),
            (Some(_), Some(_)) | (None, None) => {}
        }
    }
    found
}

/// The certification of an installed codex: its schema dump holds the
/// committed subset unchanged and lists every method the hub speaks with
/// the params type the manifest names. Prints the codex version and each
/// difference.
#[test]
#[ignore = "run by hand: needs a codex binary on PATH"]
fn installed_codex_schema_matches_the_committed_subset() -> Result<()> {
    let version = Command::new("codex").arg("--version").output()?;
    let version = String::from_utf8(version.stdout)?.trim().to_owned();
    let dump = TempDir::new()?;
    let home = TempDir::new()?;
    let status = Command::new("codex")
        .args([
            "app-server",
            "generate-json-schema",
            "--experimental",
            "--out",
        ])
        .arg(dump.path())
        .env("CODEX_HOME", home.path())
        .status()?;
    ensure!(
        status.success(),
        "codex app-server generate-json-schema --experimental failed"
    );
    let committed_dir = schema_dir(workspace_root()?);
    let mut found = Vec::new();
    for file in schema_files() {
        let committed = read_json(&committed_dir.join(file))?;
        match read_json(&dump.path().join(file)) {
            Ok(installed) => found.extend(differences(file, &committed, &installed)),
            Err(_) => found.push(format!("{file}: missing")),
        }
    }
    for method in METHODS {
        let listing = read_json(&dump.path().join(method.direction.schema_file()))?;
        let alternatives = listing
            .get("oneOf")
            .or_else(|| listing.get("anyOf"))
            .and_then(Value::as_array)
            .context("a method listing is a union")?;
        let entry = alternatives
            .iter()
            .find(|entry| entry["properties"]["method"]["enum"] == json!([method.method]));
        match (entry, method.params) {
            (None, _) => found.push(format!("method {}: missing", method.method)),
            (Some(entry), Some(params)) => {
                let expected = json!(format!("#/definitions/{params}"));
                if entry["properties"]["params"]["$ref"] != expected {
                    found.push(format!("method {}: params are not {params}", method.method));
                }
            }
            (Some(_), None) => {}
        }
    }
    println!(
        "{version}: {} differences from {CODEX_VERSION}",
        found.len()
    );
    for line in &found {
        println!("  {line}");
    }
    assert!(
        found.is_empty(),
        "{version} differs from the committed {CODEX_VERSION} subset"
    );
    Ok(())
}
