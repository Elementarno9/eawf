//! The closed error-code and exit-status sets against the contract fixture,
//! the generated reference pages, and the shape of the `--json` envelopes.

use std::collections::BTreeSet;
use std::path::PathBuf;

use eawf_model::error::{
    DomainError, ErrorCode, ExitCode, RefusalEnvelope, SuccessEnvelope, UnknownExitStatus,
    render_errors_page, render_exit_codes_page, render_json,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("data/error-codes.txt");

/// One `code exit` row per code, in declaration order; `none` for a code
/// with no exit.
fn enum_rows() -> Vec<String> {
    ErrorCode::ALL
        .iter()
        .map(|code| {
            let exit = code
                .exit()
                .map_or_else(|| "none".to_owned(), |exit| exit.code().to_string());
            format!("{} {exit}", code.as_str())
        })
        .collect()
}

/// Compares the enum with a fixture text and names every difference.
fn compare_with_fixture(fixture: &str) -> Result<(), String> {
    let fixture_rows: Vec<String> = fixture.lines().map(str::to_owned).collect();
    let enum_rows = enum_rows();
    let fixture_set: BTreeSet<&String> = fixture_rows.iter().collect();
    let enum_set: BTreeSet<&String> = enum_rows.iter().collect();
    let only_fixture: Vec<&&String> = fixture_set.difference(&enum_set).collect();
    let only_enum: Vec<&&String> = enum_set.difference(&fixture_set).collect();
    if only_fixture.is_empty() && only_enum.is_empty() && fixture_rows == enum_rows {
        Ok(())
    } else {
        Err(format!(
            "fixture rows not in the enum: {only_fixture:?}; enum rows not in the fixture: {only_enum:?}; fixture has {} rows, the enum {}",
            fixture_rows.len(),
            enum_rows.len()
        ))
    }
}

#[test]
fn error_codes_match_contract() {
    assert_eq!(compare_with_fixture(FIXTURE), Ok(()));
    assert_eq!(FIXTURE.lines().count(), 71);

    // The first 14 codes are the ones kept from 0.7.4, the other 57 added.
    assert_eq!(ErrorCode::ALL[13], ErrorCode::ProtectedApprovalRequired);
    assert_eq!(ErrorCode::ALL[14], ErrorCode::UsageError);
    let leak = ErrorCode::ImportLeakRefused;
    assert_eq!(ErrorCode::ALL[70], leak);
    assert_eq!(leak.as_str(), "import_leak_refused");
    assert_eq!(leak.exit(), Some(ExitCode::ValidationError));
    let distinct: BTreeSet<&str> = ErrorCode::ALL.iter().map(|code| code.as_str()).collect();
    assert_eq!(distinct.len(), 71);

    // The wire name is the name the fixture holds, both ways.
    for code in ErrorCode::ALL {
        let wire = serde_json::to_value(code).unwrap();
        assert_eq!(wire, Value::String(code.as_str().to_owned()));
        assert_eq!(serde_json::from_value::<ErrorCode>(wire).unwrap(), code);
    }
    assert!(serde_json::from_value::<ErrorCode>(json!("not_found")).is_err());
    assert!(serde_json::from_value::<ErrorCode>(json!("")).is_err());

    // Fire proof: one code more, or one exit changed, fails the comparison.
    let extra = format!("{FIXTURE}hub_on_fire 5\n");
    let error = compare_with_fixture(&extra).unwrap_err();
    assert!(error.contains("hub_on_fire 5"), "{error}");
    let changed = FIXTURE.replace("busy 3\n", "busy 4\n");
    assert_ne!(changed, FIXTURE);
    let error = compare_with_fixture(&changed).unwrap_err();
    assert!(
        error.contains("busy 4") && error.contains("busy 3"),
        "{error}"
    );
    let missing = FIXTURE.replace("jail_unavailable none\n", "");
    let error = compare_with_fixture(&missing).unwrap_err();
    assert!(error.contains("jail_unavailable none"), "{error}");
}

#[test]
fn exit_codes_closed_set() {
    let statuses: Vec<(u8, &str)> = ExitCode::ALL
        .iter()
        .map(|exit| (exit.code(), exit.name()))
        .collect();
    assert_eq!(
        statuses,
        [
            (0, "OK"),
            (1, "USER_ERROR"),
            (2, "VALIDATION_ERROR"),
            (3, "STATE_CONFLICT"),
            (4, "DAEMON_UNREACHABLE"),
            (5, "INTERNAL_ERROR"),
            (6, "NEEDS_OPERATOR"),
        ]
    );
    assert!(
        ExitCode::ALL
            .iter()
            .all(|exit| exit.name() != "ATTACH_FAILURE")
    );

    for exit in ExitCode::ALL {
        assert_eq!(ExitCode::try_from(exit.code()), Ok(exit));
        assert_eq!(serde_json::to_value(exit).unwrap(), json!(exit.code()));
    }
    assert_eq!(ExitCode::try_from(7), Err(UnknownExitStatus(7)));
    assert_eq!(ExitCode::try_from(u8::MAX), Err(UnknownExitStatus(u8::MAX)));
    assert!(serde_json::from_value::<ExitCode>(json!(7)).is_err());
    assert!(serde_json::from_value::<ExitCode>(json!(-1)).is_err());
    assert!(serde_json::from_value::<ExitCode>(json!("USER_ERROR")).is_err());

    let guard = ErrorCode::TransitionGuardFailed;
    assert_eq!(guard.exit(), Some(ExitCode::StateConflict));
    assert_eq!(
        guard.exit_for_operation("ship.open"),
        Some(ExitCode::UserError)
    );
    assert_eq!(
        guard.exit_for_operation("domain.transition.apply"),
        Some(ExitCode::StateConflict)
    );
    assert_eq!(guard.exit_for_operation(""), Some(ExitCode::StateConflict));
    assert_eq!(
        ErrorCode::IllegalTransition.exit_for_operation("ship.open"),
        Some(ExitCode::StateConflict)
    );
    assert_eq!(ErrorCode::JailUnavailable.exit(), None);
    assert_eq!(
        ErrorCode::JailUnavailable.exit_for_operation("ship.open"),
        None
    );
    let without_exit: Vec<ErrorCode> = ErrorCode::ALL
        .into_iter()
        .filter(|code| code.exit().is_none())
        .collect();
    assert_eq!(without_exit, [ErrorCode::JailUnavailable]);
}

fn reference_page(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/reference")
        .join(name)
}

/// Checks a checked-in page against its rendering: every name must have a
/// row, then the bytes must match.
fn check_page(checked_in: &str, rendered: &str, names: &[&str]) -> Result<(), String> {
    let missing: Vec<&&str> = names
        .iter()
        .filter(|name| !checked_in.contains(&format!("| `{name}` |")))
        .collect();
    if !missing.is_empty() {
        return Err(format!("the page has no row for {missing:?}"));
    }
    if checked_in != rendered {
        return Err(
            "the page differs from the rendering; run the test with EAWF_BLESS=1".to_owned(),
        );
    }
    Ok(())
}

#[test]
fn error_pages_up_to_date() {
    let code_names: Vec<&str> = ErrorCode::ALL.iter().map(|code| code.as_str()).collect();
    let exit_names: Vec<&str> = ExitCode::ALL.iter().map(|exit| exit.name()).collect();
    let pages = [
        ("errors.md", render_errors_page(), code_names.clone()),
        ("exit-codes.md", render_exit_codes_page(), exit_names),
    ];
    let bless = std::env::var_os("EAWF_BLESS").is_some_and(|value| value == "1");
    for (name, rendered, names) in &pages {
        let path = reference_page(name);
        if bless {
            std::fs::write(&path, rendered).unwrap();
        }
        let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(
            check_page(&checked_in, rendered, names),
            Ok(()),
            "{}",
            path.display()
        );
    }

    // errors.md holds one table row per code, each with the code's exit.
    let errors_page = &pages[0].1;
    let rows: Vec<&str> = errors_page
        .lines()
        .filter(|line| line.starts_with("| `"))
        .collect();
    assert_eq!(rows.len(), 71);
    for (row, code) in rows.iter().zip(ErrorCode::ALL) {
        let exit = code.exit().map_or_else(
            || "none".to_owned(),
            |exit| format!("{} `{}`", exit.code(), exit.name()),
        );
        assert!(
            row.starts_with(&format!("| `{}` | {exit}", code.as_str())),
            "{row}"
        );
    }

    // Fire proof: a page with the row of one code removed names that code.
    let busy_row = rows
        .iter()
        .find(|row| row.starts_with("| `busy` |"))
        .unwrap();
    let without_busy = errors_page.replace(&format!("{busy_row}\n"), "");
    let error = check_page(&without_busy, errors_page, &code_names).unwrap_err();
    assert!(error.contains("\"busy\""), "{error}");
    let error = check_page("", errors_page, &code_names).unwrap_err();
    assert!(error.contains("schema_validation_failed"), "{error}");
}

fn refusal() -> RefusalEnvelope {
    RefusalEnvelope {
        operation: "milestone show".to_owned(),
        exit: ExitCode::UserError,
        errors: vec![DomainError {
            code: ErrorCode::IdentityNotFound,
            message: "MLS-0099 does not exist".to_owned(),
            entity_ref: Some("MLS-0099".to_owned()),
            guard: None,
            remediation: "run eawf milestone list".to_owned(),
        }],
        message: None,
        correlation_id: None,
    }
}

/// The keys of a JSON object in document order; none for any other value.
fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .map(String::as_str)
        .collect()
}

#[test]
fn domain_error_envelope_shape() {
    let rendered = render_json(&refusal()).unwrap();
    assert_eq!(
        rendered,
        r#"{
  "correlation_id": null,
  "errors": [
    {
      "code": "identity_not_found",
      "entity_ref": "MLS-0099",
      "guard": null,
      "message": "MLS-0099 does not exist",
      "remediation": "run eawf milestone list"
    }
  ],
  "exit_code": 1,
  "exit_name": "USER_ERROR",
  "message": null,
  "operation": "milestone show",
  "status": "refused"
}"#
    );
    let parsed: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(
        keys(&parsed),
        [
            "correlation_id",
            "errors",
            "exit_code",
            "exit_name",
            "message",
            "operation",
            "status"
        ]
    );
    assert_eq!(
        keys(&parsed["errors"][0]),
        ["code", "entity_ref", "guard", "message", "remediation"]
    );
    assert_eq!(
        serde_json::from_str::<RefusalEnvelope>(&rendered).unwrap(),
        refusal()
    );

    // A code-less failure: an empty errors list, its cause as the message
    // and a correlation id round-trip unchanged.
    let mut bare = refusal();
    bare.errors.clear();
    bare.message = Some("hub answered JSON-RPC error -32603".to_owned());
    bare.correlation_id = Some("17".to_owned());
    let text = render_json(&bare).unwrap();
    let document: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(document["message"], "hub answered JSON-RPC error -32603");
    assert_eq!(document["errors"], json!([]));
    assert_eq!(
        serde_json::from_str::<RefusalEnvelope>(&text).unwrap(),
        bare
    );

    let success = SuccessEnvelope {
        status: eawf_model::error::OkStatus::Ok,
        operation: "milestone show".to_owned(),
        result: json!({"title": "T", "key": "MLS-0001"}),
    };
    let rendered = render_json(&success).unwrap();
    assert_eq!(
        rendered,
        "{\n  \"operation\": \"milestone show\",\n  \"result\": {\n    \"key\": \"MLS-0001\",\n    \"title\": \"T\"\n  },\n  \"status\": \"ok\"\n}"
    );
    assert_eq!(
        serde_json::from_str::<SuccessEnvelope<Value>>(&rendered).unwrap(),
        success
    );

    // An unknown field is refused at every level.
    let mut with_extra = parsed.clone();
    with_extra["extra"] = json!(1);
    assert!(serde_json::from_value::<RefusalEnvelope>(with_extra).is_err());
    let mut item_extra = parsed["errors"][0].clone();
    item_extra["extra"] = json!(1);
    assert!(serde_json::from_value::<DomainError>(item_extra.clone()).is_err());
    let mut nested_extra = parsed.clone();
    nested_extra["errors"][0] = item_extra;
    assert!(serde_json::from_value::<RefusalEnvelope>(nested_extra).is_err());
    let mut success_extra: Value = serde_json::from_str(&rendered).unwrap();
    success_extra["extra"] = json!(1);
    assert!(serde_json::from_value::<SuccessEnvelope<Value>>(success_extra).is_err());

    // A wrong status, a missing key, or an exit name that is not the
    // exit code's own (such as the dropped alias ATTACH_FAILURE) is refused.
    let mut wrong_status = parsed.clone();
    wrong_status["status"] = json!("ok");
    assert!(serde_json::from_value::<RefusalEnvelope>(wrong_status).is_err());
    let mut no_operation = parsed.clone();
    no_operation.as_object_mut().unwrap().remove("operation");
    assert!(serde_json::from_value::<RefusalEnvelope>(no_operation).is_err());
    let mut number_message = parsed.clone();
    number_message["message"] = json!(5);
    assert!(serde_json::from_value::<RefusalEnvelope>(number_message).is_err());
    let mut alias = parsed.clone();
    alias["exit_code"] = json!(4);
    alias["exit_name"] = json!("ATTACH_FAILURE");
    assert!(serde_json::from_value::<RefusalEnvelope>(alias).is_err());
    let mut mismatch = parsed;
    mismatch["exit_name"] = json!("STATE_CONFLICT");
    assert!(serde_json::from_value::<RefusalEnvelope>(mismatch).is_err());
}
