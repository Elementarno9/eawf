//! The question set record: the closed gate and `on_seal` sets, the
//! touchpoint table, the bounds of the set and its questions, and the
//! committed forms of a sealed answer.

use std::collections::BTreeSet;
use std::fmt::Debug;

use eawf_model::decision::DecisionBy;
use eawf_model::error::{DomainError, ErrorCode, ExitCode};
use eawf_model::question::{
    CommittedForm, DisplayBlock, Gate, LOGIN_NOTICE, OnSeal, OptionEffect, PLAN_LOGIN_NOTICE,
    Question, QuestionKind, QuestionSet, QuestionStatus, Resolution, Select, login_question,
};
use eawf_model::seal::{ApprovalBy, ApprovalKind};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The 14 gates, in the order of the closed set.
const GATES: [&str; 14] = [
    "plan",
    "ship_open",
    "accept",
    "prerelease",
    "release",
    "envelope",
    "budget",
    "cleanup",
    "restore",
    "memory",
    "fork",
    "decision",
    "login",
    "web",
];

/// The 11 `on_seal` variants, each with its exact field names.
const ON_SEAL: [(&str, &[&str]); 11] = [
    ("ApplyPlan", &["plan"]),
    ("ShipOpen", &["milestone"]),
    ("Accept", &["branch", "sha", "prerelease"]),
    ("Release", &["version", "sha"]),
    ("AmendEnvelope", &["delta"]),
    ("RecordDecision", &["draft"]),
    ("Delete", &["paths"]),
    ("SetLogin", &["provider", "value"]),
    ("ContinueJob", &["job", "round"]),
    ("GrantWeb", &["job"]),
    ("None", &[]),
];

/// A valid `on_seal` value of the named variant.
fn on_seal(variant: &str) -> Value {
    match variant {
        "ApplyPlan" => json!({"variant": "ApplyPlan", "plan": "PRV-0001"}),
        "ShipOpen" => json!({"variant": "ShipOpen", "milestone": "MLS-0001"}),
        "Accept" => {
            json!({"variant": "Accept", "branch": "feature/abc-v0.1", "sha": "1a2b3c4", "prerelease": true})
        }
        "Release" => json!({"variant": "Release", "version": "0.1.0", "sha": "1a2b3c4"}),
        "AmendEnvelope" => {
            json!({"variant": "AmendEnvelope", "delta": "+write_claims: crates/abc/src/lib.rs"})
        }
        "RecordDecision" => json!({
            "variant": "RecordDecision",
            "draft": {"title": "Keep one cache per repository", "ruling": "One cache file per repository.", "supersedes": ["D9"]}
        }),
        "Delete" => json!({"variant": "Delete", "paths": ["target/old"]}),
        "SetLogin" => json!({"variant": "SetLogin", "provider": "claude", "value": "none"}),
        "ContinueJob" => json!({"variant": "ContinueJob", "job": "JOB-0001", "round": 1}),
        "GrantWeb" => json!({"variant": "GrantWeb", "job": "JOB-0001"}),
        _ => json!({"variant": variant}),
    }
}

fn option(id: &str, label: &str, effect: &str) -> Value {
    json!({
        "id": id,
        "label": label,
        "effect": effect,
        "consequence": "the hub applies it",
        "cost": "none",
        "recommended": false,
        "overrides": [],
        "display": [],
        "origin": "asker"
    })
}

/// A valid fork question with key `ACT-<number>`.
fn question(number: u32) -> Value {
    json!({
        "key": format!("ACT-{number:04}"),
        "revision": 1,
        "kind": "fork",
        "gate": "fork",
        "protected": false,
        "subject_ref": "eawf://ABC/milestone/MLS-0001",
        "bound_digest": null,
        "header": "Cache",
        "question": "Keep one cache per repository?",
        "explanation": {"summary": "The cache layout decides the rebuild cost.", "terms": []},
        "select": "single",
        "options": [option("keep", "Keep one", "choose"), option("split", "Split per Batch", "choose")],
        "allow_custom": true,
        "depends_on": [],
        "bulk_eligible": false,
        "display": [],
        "on_seal": {"variant": "None"},
        "status": "WAITING",
        "resolution": null
    })
}

/// A valid approval question.
fn approval() -> Value {
    let mut value = question(1);
    value["kind"] = json!("approval");
    value["gate"] = json!("plan");
    value["allow_custom"] = json!(false);
    value["on_seal"] = on_seal("ApplyPlan");
    value["options"] = json!([
        option("approve", "Approve", "approve"),
        option("reject", "Reject", "reject")
    ]);
    value
}

fn set(count: u32) -> Value {
    json!({
        "key": "QSET-0001",
        "revision": 1,
        "title": "Choices left by the spec agents",
        "scope_ref": "eawf://ABC/milestone/MLS-0001",
        "asked_by": {"principal": "agent", "run": "RUN-00000001"},
        "questions": (1..=count).map(|n| format!("ACT-{n:04}")).collect::<Vec<_>>(),
        "bulk": {"all_recommended": true}
    })
}

fn parse_question(value: &Value) -> Result<Question, DomainError> {
    Question::parse(&value.to_string())
}

/// Parses the set and its questions; a question refusal is the set's.
fn parse_set(set: &Value, questions: &[Value]) -> Result<QuestionSet, DomainError> {
    let questions = questions
        .iter()
        .map(parse_question)
        .collect::<Result<Vec<_>, _>>()?;
    QuestionSet::parse(&set.to_string(), &questions)
}

fn assert_schema_refusal<T: Debug>(result: Result<T, DomainError>, case: &str) {
    let code = result.as_ref().err().map(|error| error.code);
    assert_eq!(
        code,
        Some(ErrorCode::SchemaValidationFailed),
        "{case}: {result:?}"
    );
}

fn round_trips<T: Serialize + DeserializeOwned>(value: &Value) -> bool {
    serde_json::from_value::<T>(value.clone())
        .ok()
        .and_then(|parsed| serde_json::to_value(parsed).ok())
        .as_ref()
        == Some(value)
}

/// Returns the names a closed string enum's JSON Schema admits, written as
/// either an `enum` list or a `oneOf` of `const` values.
fn schema_names(schema: &Value) -> BTreeSet<String> {
    let listed = schema["enum"].as_array().into_iter().flatten();
    let one_of = schema["oneOf"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|item| {
            item["enum"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![item["const"].clone()])
        });
    listed
        .cloned()
        .chain(one_of)
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

#[test]
fn question_closed_sets_gate_admits_exactly_fourteen() {
    for gate in GATES {
        assert!(round_trips::<Gate>(&json!(gate)), "{gate}");
        let mut value = question(1);
        value["gate"] = json!(gate);
        let parsed = parse_question(&value).unwrap();
        assert_eq!(serde_json::to_value(parsed.gate).unwrap(), json!(gate));
    }
    let schema = serde_json::to_value(schemars::schema_for!(Gate)).unwrap();
    let names: BTreeSet<String> = GATES.iter().map(|g| (*g).to_owned()).collect();
    assert_eq!(schema_names(&schema), names);
    for gate in [
        "ship-open",
        "Plan",
        "merge",
        "budget_overrun",
        "approval",
        "",
    ] {
        let mut value = question(1);
        value["gate"] = json!(gate);
        assert_schema_refusal(parse_question(&value), gate);
    }
}

#[test]
fn question_closed_sets_on_seal_admits_exactly_eleven_variants() {
    for (variant, fields) in ON_SEAL {
        let sample = on_seal(variant);
        assert!(round_trips::<OnSeal>(&sample), "{variant}");
        let keys: BTreeSet<&str> = sample
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .filter(|key| *key != "variant")
            .collect();
        assert_eq!(keys, fields.iter().copied().collect(), "{variant}");
        let mut value = question(1);
        value["on_seal"] = sample;
        parse_question(&value).unwrap();
    }
    let schema = serde_json::to_value(schemars::schema_for!(OnSeal)).unwrap();
    let variants: BTreeSet<(String, BTreeSet<String>)> = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let properties = item["properties"].as_object().unwrap();
            let name = properties["variant"]["const"].as_str().unwrap().to_owned();
            let fields = properties
                .keys()
                .filter(|key| *key != "variant")
                .cloned()
                .collect();
            (name, fields)
        })
        .collect();
    let expected: BTreeSet<(String, BTreeSet<String>)> = ON_SEAL
        .iter()
        .map(|(name, fields)| {
            (
                (*name).to_owned(),
                fields.iter().map(|f| (*f).to_owned()).collect(),
            )
        })
        .collect();
    assert_eq!(variants, expected);
}

#[test]
fn question_closed_sets_on_seal_refuses_other_variants_and_extra_fields() {
    for variant in ["Merge", "apply_plan", "Cancel", "none", ""] {
        let mut value = question(1);
        value["on_seal"] = json!({"variant": variant});
        assert_schema_refusal(parse_question(&value), variant);
    }
    for (variant, fields) in ON_SEAL {
        let mut extra = on_seal(variant);
        extra["extra"] = json!(1);
        let mut value = question(1);
        value["on_seal"] = extra;
        assert_schema_refusal(
            parse_question(&value),
            &format!("{variant} with an extra field"),
        );
        for field in fields {
            let mut missing = on_seal(variant);
            missing.as_object_mut().unwrap().remove(*field);
            let mut value = question(1);
            value["on_seal"] = missing;
            assert_schema_refusal(
                parse_question(&value),
                &format!("{variant} without {field}"),
            );
        }
    }
    let mut value = question(1);
    value["on_seal"] = json!("None");
    assert_schema_refusal(parse_question(&value), "a bare variant name");
}

#[test]
fn question_closed_sets_admit_the_other_closed_values() {
    let cases: [(&[&str], &str, &str); 4] = [
        (&["approval", "fork", "decision"], "kind", "survey"),
        (&["single", "multi"], "select", "many"),
        (
            &["CREATED", "WAITING", "SEALED", "WITHDRAWN"],
            "status",
            "OPEN",
        ),
        (&["approval", "fork", "decision"], "kind", "Approval"),
    ];
    for (admitted, field, refused) in cases {
        for name in admitted {
            let mut value = if *name == "approval" {
                approval()
            } else {
                question(1)
            };
            value[field] = json!(name);
            parse_question(&value).unwrap();
        }
        let mut value = question(1);
        value[field] = json!(refused);
        assert_schema_refusal(parse_question(&value), refused);
    }
    for effect in ["approve", "reject", "revise", "choose"] {
        let mut value = question(1);
        value["options"][0]["effect"] = json!(effect);
        parse_question(&value).unwrap();
    }
    let mut value = question(1);
    value["options"][0]["effect"] = json!("accept");
    assert_schema_refusal(parse_question(&value), "effect accept");
    let mut value = question(1);
    value["options"][0]["origin"] = json!("agent");
    assert_schema_refusal(parse_question(&value), "origin agent");
    for kind in [
        "text",
        "table",
        "tree",
        "diff",
        "wireframe",
        "diagram",
        "link",
    ] {
        let mut value = question(1);
        value["display"] = json!([display(kind)]);
        parse_question(&value).unwrap();
    }
    let mut value = question(1);
    value["display"] = json!([{"kind": "image", "id": "d1", "href": "a.png"}]);
    assert_schema_refusal(parse_question(&value), "display kind image");
    let mut value = question(1);
    value["extra"] = json!(true);
    assert_schema_refusal(parse_question(&value), "an unknown question field");
}

/// A valid display block of the named kind.
fn display(kind: &str) -> Value {
    match kind {
        "text" => json!({"kind": "text", "id": "d1", "markdown": "Plain text."}),
        "table" => json!({"kind": "table", "id": "d1", "columns": ["path"], "rows": [["a"]]}),
        "tree" => json!({"kind": "tree", "id": "d1", "nodes": [{"depth": 0, "label": "BAT-0001"}]}),
        "diff" => json!({"kind": "diff", "id": "d1", "path": "src/lib.rs", "unified": "+a"}),
        "wireframe" => json!({"kind": "wireframe", "id": "d1", "ascii": "[ ok ]", "width": 100}),
        "diagram" => {
            json!({"kind": "diagram", "id": "d1", "ascii": "a -> b", "format": "svg", "source": "<svg/>"})
        }
        _ => json!({"kind": "link", "id": "d1", "href": "docs/plan.md", "summary": "the plan"}),
    }
}

/// One row of the touchpoint table: a touchpoint asked as a question set,
/// with the setting leaves its gate reads before it asks.
#[derive(Debug, Clone)]
struct Row {
    touchpoint: &'static str,
    case: &'static str,
    kind: &'static str,
    gate: &'static str,
    on_seal: &'static str,
    protected: bool,
    bulk_eligible: bool,
    leaves: &'static [&'static str],
}

const FORKS: &[&str] = &["approvals.forks", "approvals.forks_window_minutes"];

/// Every touchpoint of the catalogue asked as a question set, copied from
/// the touchpoint table of the approvals spec. A cell that varies by case
/// is one row per case.
#[rustfmt::skip]
const TOUCHPOINTS: &[Row] = &[
    Row { touchpoint: "T5", case: "new scope", kind: "approval", gate: "plan", on_seal: "ApplyPlan", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T5", case: "patch plan", kind: "approval", gate: "plan", on_seal: "ApplyPlan", protected: false, bulk_eligible: false, leaves: &["approvals.plan"] },
    Row { touchpoint: "T8", case: "", kind: "approval", gate: "envelope", on_seal: "AmendEnvelope", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T9", case: "default", kind: "fork", gate: "fork", on_seal: "None", protected: false, bulk_eligible: false, leaves: FORKS },
    Row { touchpoint: "T9", case: "bulk", kind: "fork", gate: "fork", on_seal: "None", protected: false, bulk_eligible: true, leaves: FORKS },
    Row { touchpoint: "T9", case: "skill job round", kind: "fork", gate: "fork", on_seal: "ContinueJob", protected: false, bulk_eligible: false, leaves: FORKS },
    Row { touchpoint: "T9", case: "cancel an ACTIVE Milestone", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T10", case: "", kind: "decision", gate: "decision", on_seal: "RecordDecision", protected: false, bulk_eligible: true, leaves: FORKS },
    Row { touchpoint: "T11", case: "", kind: "decision", gate: "decision", on_seal: "RecordDecision", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T14", case: "", kind: "fork", gate: "budget", on_seal: "None", protected: false, bulk_eligible: false, leaves: &["approvals.budget_overrun"] },
    Row { touchpoint: "T16", case: "", kind: "approval", gate: "accept", on_seal: "Accept", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T18", case: "", kind: "approval", gate: "ship_open", on_seal: "ShipOpen", protected: false, bulk_eligible: false, leaves: &["approvals.ship_open"] },
    Row { touchpoint: "T20", case: "", kind: "approval", gate: "accept", on_seal: "Accept", protected: false, bulk_eligible: false, leaves: &["approvals.accept"] },
    Row { touchpoint: "T21", case: "with_accept", kind: "approval", gate: "prerelease", on_seal: "Accept", protected: false, bulk_eligible: false, leaves: &["approvals.prerelease"] },
    Row { touchpoint: "T21", case: "ask", kind: "approval", gate: "prerelease", on_seal: "Release", protected: false, bulk_eligible: false, leaves: &["approvals.prerelease"] },
    Row { touchpoint: "T22", case: "", kind: "approval", gate: "release", on_seal: "Release", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T26", case: "", kind: "approval", gate: "cleanup", on_seal: "Delete", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T27", case: "restore", kind: "approval", gate: "restore", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T28", case: "", kind: "fork", gate: "memory", on_seal: "None", protected: true, bulk_eligible: true, leaves: &[] },
    Row { touchpoint: "T31", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T32", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T33", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T34", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T35", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T36", case: "", kind: "fork", gate: "fork", on_seal: "None", protected: true, bulk_eligible: true, leaves: &[] },
    Row { touchpoint: "T38", case: "", kind: "fork", gate: "login", on_seal: "SetLogin", protected: true, bulk_eligible: false, leaves: &[] },
    Row { touchpoint: "T39", case: "", kind: "fork", gate: "web", on_seal: "GrantWeb", protected: true, bulk_eligible: false, leaves: &[] },
];

/// The touchpoints of the catalogue asked as a question set.
const QUESTION_SET_TOUCHPOINTS: [&str; 22] = [
    "T5", "T8", "T9", "T10", "T11", "T14", "T16", "T18", "T20", "T21", "T22", "T26", "T27", "T28",
    "T31", "T32", "T33", "T34", "T35", "T36", "T38", "T39",
];

/// The leaves of the gate-to-leaf rule, per gate.
const GATE_LEAVES: [(&str, &[&str]); 14] = [
    ("plan", &["approvals.plan"]),
    ("ship_open", &["approvals.ship_open"]),
    ("accept", &["approvals.accept"]),
    ("prerelease", &["approvals.prerelease"]),
    ("release", &[]),
    ("envelope", &[]),
    ("budget", &["approvals.budget_overrun"]),
    ("cleanup", &[]),
    ("restore", &[]),
    ("memory", &[]),
    ("fork", FORKS),
    ("decision", FORKS),
    ("login", &[]),
    ("web", &[]),
];

/// Builds the question the hub opens for `row` and checks it against the
/// row: the closed model accepts it, it carries the row's kind, gate,
/// `on_seal` variant, `protected` and `bulk_eligible`, and it reads exactly
/// the row's leaves.
fn check_row(row: &Row) -> Result<(), String> {
    let mut value = if row.kind == "approval" {
        approval()
    } else {
        question(1)
    };
    value["kind"] = json!(row.kind);
    value["gate"] = json!(row.gate);
    value["on_seal"] = on_seal(row.on_seal);
    value["protected"] = json!(row.protected);
    value["bulk_eligible"] = json!(row.bulk_eligible);
    let built = parse_question(&value).map_err(|error| format!("{row:?}: {error:?}"))?;
    let shape = serde_json::to_value(&built).map_err(|error| error.to_string())?;
    let found = (
        shape["kind"].clone(),
        shape["gate"].clone(),
        shape["on_seal"]["variant"].clone(),
        built.protected,
        built.bulk_eligible,
        built.leaves(),
    );
    let expected = (
        json!(row.kind),
        json!(row.gate),
        json!(row.on_seal),
        row.protected,
        row.bulk_eligible,
        row.leaves,
    );
    if found == expected {
        Ok(())
    } else {
        Err(format!(
            "{} {}: built {found:?}, the table says {expected:?}",
            row.touchpoint, row.case
        ))
    }
}

#[test]
fn touchpoint_table() {
    for row in TOUCHPOINTS {
        assert_eq!(check_row(row), Ok(()));
    }
    let touchpoints: BTreeSet<&str> = TOUCHPOINTS.iter().map(|row| row.touchpoint).collect();
    assert_eq!(touchpoints, QUESTION_SET_TOUCHPOINTS.into_iter().collect());
    let gates: BTreeSet<&str> = TOUCHPOINTS.iter().map(|row| row.gate).collect();
    assert_eq!(gates, GATES.into_iter().collect());

    for (gate, leaves) in GATE_LEAVES {
        let parsed: Gate = serde_json::from_value(json!(gate)).unwrap();
        assert_eq!(parsed.leaves(), leaves, "{gate}");
    }
    assert_eq!(
        GATE_LEAVES.map(|(gate, _)| gate),
        GATES,
        "the gate-to-leaf rule covers every gate"
    );

    // A patch plan question built as protected reads no leaf, so
    // `approvals.plan = "auto_patch"` could never answer it.
    let patch = TOUCHPOINTS
        .iter()
        .find(|row| row.touchpoint == "T5" && row.case == "patch plan")
        .unwrap();
    let protected_patch = Row {
        protected: true,
        ..patch.clone()
    };
    assert!(check_row(&protected_patch).is_err());
}

#[test]
fn question_set_bounds_valid_set_passes() {
    let parsed = parse_set(&set(2), &[question(1), question(2)]).unwrap();
    assert_eq!(parsed.questions.len(), 2);
    let mut intro = set(1);
    intro["intro"] = json!("x".repeat(2_000));
    intro["title"] = json!("t".repeat(72));
    parse_set(&intro, &[question(1)]).unwrap();
    parse_question(&approval()).unwrap();
}

#[test]
fn question_set_bounds_refuse_title_and_intro() {
    let mut value = set(1);
    value["title"] = json!("t".repeat(73));
    assert_schema_refusal(parse_set(&value, &[question(1)]), "title 73");
    let mut value = set(1);
    value["intro"] = json!("x".repeat(2_001));
    assert_schema_refusal(parse_set(&value, &[question(1)]), "intro 2001");
    let mut value = set(1);
    value["revision"] = json!(0);
    assert_schema_refusal(parse_set(&value, &[question(1)]), "revision 0");
}

#[test]
fn question_set_bounds_refuse_zero_or_sixty_five_questions() {
    assert_schema_refusal(parse_set(&set(0), &[]), "0 questions");
    let sixty_four: Vec<Value> = (1..=64).map(question).collect();
    parse_set(&set(64), &sixty_four).unwrap();
    let sixty_five: Vec<Value> = (1..=65).map(question).collect();
    assert_schema_refusal(parse_set(&set(65), &sixty_five), "65 questions");
}

#[test]
fn question_set_bounds_refuse_header_and_question_text() {
    let mut value = question(1);
    value["header"] = json!("h".repeat(12));
    value["question"] = json!(format!("{}?", "q".repeat(299)));
    parse_question(&value).unwrap();
    let cases = [
        ("header", json!("h".repeat(13)), "header 13"),
        (
            "question",
            json!(format!("{}?", "q".repeat(300))),
            "question 301",
        ),
        ("question", json!("Keep one cache."), "no question mark"),
    ];
    for (field, text, case) in cases {
        let mut value = question(1);
        value[field] = text;
        assert_schema_refusal(parse_question(&value), case);
    }
    let mut value = question(1);
    value["explanation"]["summary"] = json!("s".repeat(241));
    assert_schema_refusal(parse_question(&value), "summary 241");
    let mut value = question(1);
    value["explanation"]["body"] = json!("b".repeat(4_001));
    assert_schema_refusal(parse_question(&value), "body 4001");
}

#[test]
fn question_set_bounds_refuse_authored_option_count() {
    let mut one = question(1);
    one["options"] = json!([option("keep", "Keep one", "choose")]);
    assert_schema_refusal(parse_question(&one), "1 option");
    let five: Vec<Value> = (1..=5)
        .map(|n| option(&format!("o{n}"), &format!("Option {n}"), "choose"))
        .collect();
    let mut value = question(1);
    value["options"] = json!(five);
    assert_schema_refusal(parse_question(&value), "5 options");
    let mut added = five;
    added[4]["origin"] = json!("operator");
    let mut value = question(1);
    value["options"] = json!(added);
    parse_question(&value).unwrap();
}

#[test]
fn question_set_bounds_refuse_option_id() {
    for id in ["a", "a_1", &format!("a{}", "b".repeat(31))] {
        let mut value = question(1);
        value["options"][0]["id"] = json!(id);
        parse_question(&value).unwrap();
    }
    for id in [
        "",
        "A",
        "1a",
        "_a",
        "a-b",
        "keep me",
        &format!("a{}", "b".repeat(32)),
        "split",
    ] {
        let mut value = question(1);
        value["options"][0]["id"] = json!(id);
        assert_schema_refusal(parse_question(&value), id);
    }
}

#[test]
fn question_set_bounds_refuse_label() {
    let mut value = question(1);
    value["options"][0]["label"] = json!("l".repeat(60));
    parse_question(&value).unwrap();
    for label in [
        "l".repeat(61),
        "Split per Batch".to_owned(),
        "Keep, one".to_owned(),
    ] {
        let mut value = question(1);
        value["options"][0]["label"] = json!(label);
        assert_schema_refusal(parse_question(&value), &label);
    }
}

#[test]
fn question_set_bounds_refuse_recommendation() {
    let mut both = question(1);
    for at in 0..2 {
        both["options"][at]["recommended"] = json!(true);
        both["options"][at]["recommended_reason"] = json!("It is the cheaper path.");
    }
    assert_schema_refusal(parse_question(&both), "two recommended, single");
    both["select"] = json!("multi");
    parse_question(&both).unwrap();
    let mut no_reason = question(1);
    no_reason["options"][0]["recommended"] = json!(true);
    assert_schema_refusal(parse_question(&no_reason), "recommended without a reason");
    no_reason["options"][0]["recommended_reason"] = json!(" ");
    assert_schema_refusal(
        parse_question(&no_reason),
        "recommended with a blank reason",
    );
}

#[test]
fn question_set_bounds_refuse_approval_shape() {
    for (field, admitted) in [
        ("select", json!("multi")),
        ("allow_custom", json!(true)),
        ("bulk_eligible", json!(true)),
    ] {
        let mut value = approval();
        value[field] = admitted.clone();
        assert_schema_refusal(parse_question(&value), field);
        let mut fork = question(1);
        fork[field] = admitted;
        parse_question(&fork).unwrap();
    }
    let mut value = question(1);
    value["min_select"] = json!(1);
    assert_schema_refusal(parse_question(&value), "min_select on single");
}

#[test]
fn question_set_bounds_refuse_dependency_cycle() {
    let mut first = question(1);
    let mut second = question(2);
    first["depends_on"] = json!([{"question": "ACT-0002", "any_of": ["keep"]}]);
    parse_set(&set(2), &[first.clone(), second.clone()]).unwrap();
    second["depends_on"] = json!([{"question": "ACT-0001", "any_of": ["split"]}]);
    let error = parse_set(&set(2), &[first, second]).unwrap_err();
    assert_eq!(error.code, ErrorCode::QuestionSetCycle);
    assert_eq!(error.code.exit(), Some(ExitCode::ValidationError));
    assert_eq!(ExitCode::ValidationError as i32, 2);

    let mut own = question(1);
    own["depends_on"] = json!([{"question": "ACT-0001", "any_of": ["keep"]}]);
    let error = parse_set(&set(1), &[own]).unwrap_err();
    assert_eq!(error.code, ErrorCode::QuestionSetCycle);

    let mut outside = question(1);
    outside["depends_on"] = json!([{"question": "ACT-0009", "any_of": ["keep"]}]);
    assert_schema_refusal(parse_set(&set(1), &[outside]), "dependency outside the set");
}

#[test]
fn question_set_bounds_refuse_membership_mismatch() {
    assert_schema_refusal(parse_set(&set(2), &[question(2), question(1)]), "order");
    assert_schema_refusal(parse_set(&set(2), &[question(1)]), "missing question");
    let mut twice = set(2);
    twice["questions"] = json!(["ACT-0001", "ACT-0001"]);
    assert_schema_refusal(
        parse_set(&twice, &[question(1), question(1)]),
        "a key twice",
    );
}

#[test]
fn question_set_bounds_refuse_display_limits() {
    let lines = vec!["a"; 24].join("\n");
    let mut value = question(1);
    value["display"] = json!([{"kind": "text", "id": "d1", "markdown": "m", "ascii": lines}]);
    parse_question(&value).unwrap();
    let cases = [
        json!({"kind": "text", "id": "d1", "markdown": "m", "ascii": vec!["a"; 25].join("\n")}),
        json!({"kind": "text", "id": "d1", "markdown": "m", "ascii": "a".repeat(2_001)}),
        json!({"kind": "wireframe", "id": "d1", "ascii": "[ ]", "width": 101}),
        json!({"kind": "diagram", "id": "d1", "ascii": "a", "format": "svg", "source": "s".repeat(131_073)}),
        json!({"kind": "diagram", "id": "d1", "format": "mermaid", "source": "graph TD"}),
    ];
    for block in cases {
        let mut value = question(1);
        value["display"] = json!([block.clone()]);
        assert_schema_refusal(parse_question(&value), &block["kind"].to_string());
        let mut value = question(1);
        value["options"][0]["display"] = json!([block]);
        assert_schema_refusal(parse_question(&value), "option display");
    }
    let mut mermaid = question(1);
    mermaid["display"] = json!([{"kind": "diagram", "id": "d1", "ascii": "a", "format": "mermaid", "source": "s".repeat(131_073)}]);
    parse_question(&mermaid).unwrap();
}

fn resolution(by: &str, principal: &str, policy: Value) -> Value {
    json!({
        "by": by,
        "principal": principal,
        "policy": policy,
        "option_ids": ["keep"],
        "added_options": [],
        "via": "direct",
        "channel": "console",
        "shown": {"explanation": "full", "display": "ascii"},
        "decision_digest": format!("sha256:{}", "a".repeat(64)),
        "at": "2027-01-14T09:12:40Z"
    })
}

fn operator() -> Value {
    resolution("operator", "OP-0001", Value::Null)
}

#[test]
fn question_set_bounds_refuse_resolution_bounds() {
    let mut value = question(1);
    value["status"] = json!("SEALED");
    value["resolution"] = operator();
    parse_question(&value).unwrap();
    let mut two = value.clone();
    two["resolution"]["option_ids"] = json!(["keep", "split"]);
    assert_schema_refusal(parse_question(&two), "two option ids on single");
    let mut note = value.clone();
    note["resolution"]["note"] = json!("n".repeat(2_001));
    assert_schema_refusal(parse_question(&note), "note 2001");
    let mut added = value.clone();
    added["resolution"]["added_options"] = json!([{"id": "own_5", "label": "Mine"}]);
    assert_schema_refusal(parse_question(&added), "own_5");
    added["resolution"]["added_options"] = json!([{"id": "own_4", "label": "Mine"}]);
    parse_question(&added).unwrap();
    for (field, refused) in [("by", "agent"), ("via", "batch"), ("channel", "slack")] {
        let mut value = value.clone();
        value["resolution"][field] = json!(refused);
        assert_schema_refusal(parse_question(&value), refused);
    }
    for (field, refused) in [("explanation", "body"), ("display", "html")] {
        let mut value = value.clone();
        value["resolution"]["shown"][field] = json!(refused);
        assert_schema_refusal(parse_question(&value), refused);
    }
}

fn policy(leaf: &str, value: &str, layer: &str) -> Value {
    json!({"leaf": leaf, "value": value, "layer": layer})
}

fn parse_resolution(value: &Value) -> Result<Resolution, serde_json::Error> {
    serde_json::from_value(value.clone())
}

#[test]
fn resolution_committed_forms_map_the_three_by_vocabularies() {
    let by_operator = parse_resolution(&operator()).unwrap();
    assert_eq!(by_operator.approval_by().to_string(), "operator:OP-0001");
    assert_eq!(
        by_operator.decision_by().map(|by| by.to_string()),
        Some("operator:OP-0001".to_owned())
    );

    for layer in ["built_in", "user", "project", "repository", "local"] {
        let by_policy = parse_resolution(&resolution(
            "policy",
            "OP-0001",
            policy("approvals.accept", "auto_when_green", layer),
        ))
        .unwrap();
        let approval = by_policy.approval_by();
        assert_eq!(
            approval.to_string(),
            "setting:approvals.accept=auto_when_green"
        );
        let decision = by_policy.decision_by().unwrap();
        assert_eq!(
            decision.to_string(),
            "setting:approvals.accept=auto_when_green"
        );

        let by_window = parse_resolution(&resolution(
            "window_default",
            "OP-0001",
            policy("approvals.forks", "recommended_after", layer),
        ))
        .unwrap();
        let window = by_window.approval_by();
        assert_eq!(
            window.to_string(),
            "window:approvals.forks=recommended_after"
        );
        assert_eq!(by_window.decision_by(), None);

        for committed in [
            approval.to_string(),
            decision.to_string(),
            window.to_string(),
        ] {
            assert!(
                !committed.contains(layer),
                "{committed} holds layer {layer}"
            );
        }
        // The committed forms are the forms the seal and Decision models read.
        assert_eq!(ApprovalBy::try_from(approval.to_string()), Ok(approval));
        assert_eq!(ApprovalBy::try_from(window.to_string()), Ok(window));
        assert_eq!(DecisionBy::try_from(decision.to_string()), Ok(decision));
    }
}

#[test]
fn resolution_committed_forms_refuse_a_by_that_disagrees() {
    let cases = [
        resolution("operator", "agent", Value::Null),
        resolution("operator", "OP-1", Value::Null),
        resolution(
            "operator",
            "OP-0001",
            policy("approvals.plan", "auto_patch", "user"),
        ),
        resolution("policy", "OP-0001", Value::Null),
        resolution("window_default", "OP-0001", Value::Null),
        resolution("policy", "OP-0001", policy("approvals.plan", "", "user")),
        resolution(
            "policy",
            "OP-0001",
            policy("approvals.plan", "auto_patch", "env"),
        ),
    ];
    for value in cases {
        assert!(
            serde_json::from_value::<Resolution>(value.clone()).is_err(),
            "{value}"
        );
    }
    let mut round = operator();
    assert!(round_trips::<Resolution>(&round));
    round["policy"] = policy("approvals.forks", "recommended_after", "local");
    round["by"] = json!("window_default");
    assert!(round_trips::<Resolution>(&round));
}

#[test]
fn resolution_committed_forms_map_each_gate_to_its_committed_kind() {
    use CommittedForm::{Approval, DecisionLine, LocalOnly};
    let table: [(&str, CommittedForm); 14] = [
        ("plan", Approval(ApprovalKind::Plan)),
        ("envelope", Approval(ApprovalKind::Envelope)),
        ("ship_open", Approval(ApprovalKind::ShipOpen)),
        ("prerelease", Approval(ApprovalKind::Prerelease)),
        ("release", Approval(ApprovalKind::Release)),
        ("fork", Approval(ApprovalKind::Fork)),
        ("accept", Approval(ApprovalKind::Accept)),
        ("decision", DecisionLine),
        ("budget", LocalOnly),
        ("cleanup", LocalOnly),
        ("restore", LocalOnly),
        ("memory", LocalOnly),
        ("login", LocalOnly),
        ("web", LocalOnly),
    ];
    for (name, form) in table {
        let gate: Gate = serde_json::from_value(json!(name)).unwrap();
        assert_eq!(gate.committed_form(true, false), form, "{name}");
    }
    let fork: Gate = serde_json::from_value(json!("fork")).unwrap();
    assert_eq!(fork.committed_form(false, false), LocalOnly);
    let accept: Gate = serde_json::from_value(json!("accept")).unwrap();
    assert_eq!(
        accept.committed_form(true, true),
        Approval(ApprovalKind::UnmetCriterion)
    );
    assert_eq!(
        accept.committed_form(false, false),
        Approval(ApprovalKind::Accept)
    );
    for (name, _) in table {
        let gate: Gate = serde_json::from_value(json!(name)).unwrap();
        if name != "fork" && name != "accept" {
            assert_eq!(
                gate.committed_form(false, true),
                gate.committed_form(true, false),
                "{name}"
            );
        }
    }
}

/// The sentences of Anthropic's Claude Code legal page that choosing the
/// plan login shows.
const LEGAL_PAGE: &str = "says products built on the Agent SDK should use API-key authentication and does not permit routing requests through Free, Pro, Max or Ultra plan credentials on users' behalf, while it does not prevent an end user from signing in to the unmodified Claude Code binary with their own subscription";

/// The markdown of every text block in `display`.
fn texts(display: &[DisplayBlock]) -> Vec<&str> {
    display
        .iter()
        .filter_map(|block| match block {
            DisplayBlock::Text { markdown, .. } => Some(markdown.as_str()),
            DisplayBlock::Table { .. }
            | DisplayBlock::Tree { .. }
            | DisplayBlock::Diff { .. }
            | DisplayBlock::Wireframe { .. }
            | DisplayBlock::Diagram { .. }
            | DisplayBlock::Link { .. } => None,
        })
        .collect()
}

#[test]
fn login_question_offers_subscription_api_key_and_none_with_none_recommended() {
    let (set, question) = login_question("claude.ai").unwrap();
    set.validate(std::slice::from_ref(&question)).unwrap();
    let ids: Vec<&str> = question.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["subscription", "api_key", "none"]);
    assert!(question.options.iter().all(|o| !o.recommended));
    assert!(
        question
            .options
            .iter()
            .all(|o| o.effect == OptionEffect::Choose)
    );
    assert_eq!(question.kind, QuestionKind::Fork);
    assert_eq!(question.gate, Gate::Login);
    assert!(question.protected);
    assert!(question.leaves().is_empty());
    assert!(!question.allow_custom);
    assert!(!question.bulk_eligible);
    assert_eq!(question.select, Select::Single);
    assert_eq!(question.status, QuestionStatus::Waiting);
    assert_eq!(
        question.subject_ref.to_string(),
        "urn:eawf:setting:accounts.claude.auth"
    );
    assert!(matches!(&question.on_seal, OnSeal::SetLogin { provider, .. } if provider == "claude"));
    assert_eq!(set.questions, std::slice::from_ref(&question.key));
    assert!(!set.bulk.all_recommended);
}

#[test]
fn login_question_shows_the_notice_and_the_signed_in_method() {
    let (_, question) = login_question("claude.ai").unwrap();
    assert_eq!(question.explanation.body.as_deref(), Some(LOGIN_NOTICE));
    assert!(LOGIN_NOTICE.contains("Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription"));
    for command in ["claude setup-token", "eawf setup --claude-token"] {
        assert!(LOGIN_NOTICE.contains(command), "{command}");
    }
    assert!(
        LOGIN_NOTICE.ends_with(
            "eawf config set --user accounts.claude.auth followed by one of the words subscription, api_key and none."
        )
    );
    assert_eq!(
        texts(&question.display),
        ["Claude Code on this machine is signed in with: claude.ai"]
    );
}

#[test]
fn login_question_names_the_command_that_prints_its_answers() {
    let (set, question) = login_question("claude.ai").unwrap();
    let intro = set.intro.unwrap();
    assert!(intro.contains("eawf question list"), "{intro}");
    for option in &question.options {
        assert!(intro.contains(&option.id), "{intro}");
    }
}

/// A shell reads `|` as a pipe and `<` as a file, so a command with either
/// would run with an option nobody picked.
#[test]
fn login_question_shows_no_command_a_shell_would_cut_at_a_choice() {
    let (set, question) = login_question("claude.ai").unwrap();
    let shown = format!("{set:?}{question:?}");
    assert!(!shown.contains(['|', '<']), "{shown}");
}

#[test]
fn login_question_subscription_option_carries_the_legal_page_and_plan_b() {
    let (_, question) = login_question("none").unwrap();
    let subscription = &question.options[0];
    assert_eq!(texts(&subscription.display), [PLAN_LOGIN_NOTICE]);
    assert!(PLAN_LOGIN_NOTICE.contains(LEGAL_PAGE));
    assert!(PLAN_LOGIN_NOTICE.contains("Plan B"));
    assert!(PLAN_LOGIN_NOTICE.contains("providers.claude.driver = cli"));
    for other in &question.options[1..] {
        assert!(other.display.is_empty(), "{}", other.id);
    }
}

#[test]
fn login_question_refuses_a_method_longer_than_a_block_holds() {
    assert_schema_refusal(login_question(&"x".repeat(2_000)), "an overlong method");
    login_question("").unwrap();
}
