//! The seal file and the Decision row: the closed shapes, the approval row
//! sets, the ruling rules and the absence of any committed digest.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::str::FromStr;

use eawf_model::decision::{DecisionBy, DecisionRow, RowOrigin};
use eawf_model::error::{DomainError, ErrorCode, ExitCode};
use eawf_model::keys::{
    BatchKey, CriterionKey, DecisionKey, MilestoneKey, OperatorKey, PlanRevisionKey, QuestionKey,
    SettingLeaf, TaskKey, TrackKey,
};
use eawf_model::seal::{
    ApprovalBy, ApprovalChoice, ApprovalKind, ApprovalRef, ApprovalRow, Correction, High, Imported,
    ImportedFrom, Outcome, Seal, SealPlan, SealTask, SealTaskStatus, SettingAnswer, UtcTimestamp,
    Version,
};
use proptest::prelude::*;
use serde_json::{Value, json};

/// The seal example of spec 02, in its pretty form.
const SEAL_EXAMPLE: &str = r#"{
 "format": 2,
 "milestone": "MLS-0012",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "met"], ["c3", "met"]]},
  {"key": "ABC-0142", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "unmet"]]},
  {"key": "ABC-0143", "status": "DROPPED", "criteria": [["c1", "not_attempted"]]}
 ],
 "approvals": [
  {"kind": "accept", "ref": "MLS-0011", "choice": "accept", "at": "2027-01-09T11:20:05Z", "by": "setting:approvals.accept=auto_when_green"},
  {"kind": "release", "ref": "0.3.0", "choice": "approve", "at": "2027-01-09T11:42:37Z", "by": "operator:OP-0001"},
  {"kind": "plan", "ref": "PRV-0031", "choice": "approve", "at": "2027-01-14T09:12:40Z", "by": "operator:OP-0001"},
  {"kind": "fork", "ref": "ACT-0044", "choice": ["b"], "added": [], "at": "2027-01-15T10:02:11Z", "by": "window:approvals.forks=recommended_after"},
  {"kind": "ship_open", "ref": "MLS-0012", "choice": "approve", "at": "2027-01-16T17:03:11Z", "by": "operator:OP-0001"}
 ],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
}
"#;

/// The Decision row example of spec 02.
const DECISION_EXAMPLE: &str = r#"{"key": "D17", "at": "2027-01-10T16:40:02Z", "title": "Keep one cache database per repository", "ruling": "The derived cache is one SQLite file per repository; the log stays the only truth.", "supersedes": ["D9"], "by": "operator:OP-0001"}"#;

/// The seal example as a value to mutate; a test pins it to the text.
fn example() -> Value {
    json!({
        "format": 2,
        "milestone": "MLS-0012",
        "track": "TRK-CORE",
        "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
        "tasks": [
            {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "met"], ["c3", "met"]]},
            {"key": "ABC-0142", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "unmet"]]},
            {"key": "ABC-0143", "status": "DROPPED", "criteria": [["c1", "not_attempted"]]}
        ],
        "approvals": [
            {"kind": "accept", "ref": "MLS-0011", "choice": "accept", "at": "2027-01-09T11:20:05Z", "by": "setting:approvals.accept=auto_when_green"},
            {"kind": "release", "ref": "0.3.0", "choice": "approve", "at": "2027-01-09T11:42:37Z", "by": "operator:OP-0001"},
            {"kind": "plan", "ref": "PRV-0031", "choice": "approve", "at": "2027-01-14T09:12:40Z", "by": "operator:OP-0001"},
            {"kind": "fork", "ref": "ACT-0044", "choice": ["b"], "added": [], "at": "2027-01-15T10:02:11Z", "by": "window:approvals.forks=recommended_after"},
            {"kind": "ship_open", "ref": "MLS-0012", "choice": "approve", "at": "2027-01-16T17:03:11Z", "by": "operator:OP-0001"}
        ],
        "corrections": [],
        "abandoned": [],
        "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
    })
}

/// The Decision row example as a value to mutate; a test pins it to the
/// text.
fn decision_example() -> Value {
    json!({
        "key": "D17",
        "at": "2027-01-10T16:40:02Z",
        "title": "Keep one cache database per repository",
        "ruling": "The derived cache is one SQLite file per repository; the log stays the only truth.",
        "supersedes": ["D9"],
        "by": "operator:OP-0001"
    })
}

fn parse(value: &Value) -> Result<Seal, DomainError> {
    Seal::parse(&value.to_string())
}

fn assert_schema_refusal<T: Debug>(result: Result<T, DomainError>, case: &str) {
    let code = result.as_ref().err().map(|error| error.code);
    assert_eq!(
        code,
        Some(ErrorCode::SchemaValidationFailed),
        "{case}: {result:?}"
    );
}

/// Returns whether `text` holds `sha256:` or a run of 40 hex characters,
/// written apart from the model so the property checks the model.
fn holds_digest(text: &str) -> bool {
    text.contains("sha256:")
        || text
            .as_bytes()
            .windows(40)
            .any(|window| window.iter().all(u8::is_ascii_hexdigit))
}

#[test]
fn seal_model_closed_round_trips_spec_example() {
    let text: Value = serde_json::from_str(SEAL_EXAMPLE).unwrap();
    assert_eq!(text, example());
    let seal = Seal::parse(SEAL_EXAMPLE).unwrap();
    assert_eq!(seal.format, 2);
    assert_eq!(seal.tasks.len(), 3);
    assert_eq!(seal.approvals.len(), 5);
    let pretty = seal.to_pretty().unwrap();
    assert_eq!(pretty, SEAL_EXAMPLE);
    for task in &seal.tasks {
        let lines = pretty
            .lines()
            .filter(|line| line.contains(task.key.as_str()))
            .count();
        assert_eq!(lines, 1, "{} is on one line", task.key);
    }
}

#[test]
fn seal_model_closed_task_status_admits_three_values() {
    for status in ["COMPLETED", "DROPPED", "CANCELLED"] {
        let mut value = example();
        value["tasks"][0]["status"] = json!(status);
        let seal = parse(&value).unwrap();
        assert_eq!(
            serde_json::to_value(seal.tasks[0].status).unwrap(),
            json!(status)
        );
    }
    for status in ["FAILED", "ACTIVE", "completed", ""] {
        let mut value = example();
        value["tasks"][0]["status"] = json!(status);
        assert_schema_refusal(parse(&value), status);
    }
}

#[test]
fn seal_model_closed_outcome_admits_three_values() {
    for outcome in ["met", "unmet", "not_attempted"] {
        let mut value = example();
        value["tasks"][0]["criteria"][0][1] = json!(outcome);
        value["corrections"] = json!([{"milestone": "MLS-0011", "task": "ABC-0130", "criterion": "c2", "outcome": outcome}]);
        parse(&value).unwrap();
    }
    for outcome in ["partial", "MET", "notattempted"] {
        let mut value = example();
        value["tasks"][0]["criteria"][0][1] = json!(outcome);
        assert_schema_refusal(parse(&value), outcome);
        let mut value = example();
        value["corrections"] = json!([{"milestone": "MLS-0011", "task": "ABC-0130", "criterion": "c2", "outcome": outcome}]);
        assert_schema_refusal(parse(&value), outcome);
    }
    let mut value = example();
    value["tasks"][0]["criteria"][0] = json!(["c1", "met", "label"]);
    assert_schema_refusal(parse(&value), "criterion triple");
}

#[test]
fn seal_model_closed_high_has_exactly_six_keys() {
    let seal = Seal::parse(SEAL_EXAMPLE).unwrap();
    let high = serde_json::to_value(seal.high).unwrap();
    let keys: Vec<&String> = high.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["batch", "decision", "milestone", "plan", "question", "task"]
    );
    for key in ["milestone", "batch", "task", "plan", "decision", "question"] {
        let mut value = example();
        value["high"].as_object_mut().unwrap().remove(key);
        assert_schema_refusal(parse(&value), key);
    }
    for key in ["job", "run", "track"] {
        let mut value = example();
        value["high"][key] = json!(1);
        assert_schema_refusal(parse(&value), key);
    }
}

#[test]
fn seal_model_closed_parses_imported_block() {
    let mut value = example();
    value["imported"] = json!({"from": "0.7.4", "version": "0.6.5", "batches": {"BAT-0397": ["ABC-0570"], "BAT-0398": []}});
    let seal = parse(&value).unwrap();
    let imported = seal.imported.as_ref().unwrap();
    assert_eq!(imported.from, ImportedFrom::Eawf074);
    assert_eq!(imported.version.as_ref().unwrap().as_str(), "0.6.5");
    assert_eq!(imported.batches.len(), 2);
    assert_eq!(imported.batches[0].0.as_str(), "BAT-0397");
    assert_eq!(Seal::parse(&seal.to_pretty().unwrap()).unwrap(), seal);

    value["imported"]["version"] = Value::Null;
    assert_eq!(parse(&value).unwrap().imported.unwrap().version, None);

    let mut other = value.clone();
    other["imported"]["from"] = json!("0.7.3");
    assert_schema_refusal(parse(&other), "from 0.7.3");
    let mut other = value.clone();
    other["imported"]["batches"] = json!({"B-1": []});
    assert_schema_refusal(parse(&other), "batch key form");
    let mut other = value;
    other["imported"]["version"] = json!("v0.6");
    assert_schema_refusal(parse(&other), "version form");
}

#[test]
fn seal_model_closed_refuses_timestamps_outside_utc_seconds() {
    for at in [
        "2027-01-14T09:12:40+00:00",
        "2027-01-14T09:12:40.123Z",
        "2027-13-14T09:12:40Z",
        "2027-01-14 09:12:40Z",
        "2027-01-14T24:00:00Z",
        "",
    ] {
        let mut value = example();
        value["plan"]["approved_at"] = json!(at);
        assert_schema_refusal(parse(&value), at);
    }
    assert!(UtcTimestamp::from_str("2027-12-31T23:59:60Z").is_ok());
}

#[test]
fn seal_no_committed_digest_refuses_digest_named_keys() {
    for key in [
        "seal_digest",
        "batches",
        "version",
        "sealed_at",
        "merged_tree",
        "previous",
        "digests",
        "digest",
    ] {
        let mut value = example();
        value[key] = json!("x");
        assert_schema_refusal(parse(&value), key);
    }
    for pointer in ["/plan", "/tasks/0", "/approvals/0", "/high"] {
        let mut value = example();
        value.pointer_mut(pointer).unwrap()["digest"] = json!("x");
        assert_schema_refusal(parse(&value), pointer);
    }
    let mut value = example();
    value["imported"] = json!({"from": "0.7.4", "version": null, "batches": {}, "digest": "x"});
    assert_schema_refusal(parse(&value), "digest inside imported");
}

#[test]
fn seal_no_committed_digest_refuses_digest_values() {
    let sha = format!("sha256:{}", "9f2c".repeat(16));
    let tree = "0123456789abcdef0123456789abcdef01234567";
    let cases = [
        (
            "/approvals/0/by",
            json!(format!("setting:approvals.accept={sha}")),
        ),
        ("/approvals/1/choice", json!(tree)),
        ("/approvals/3/choice", json!(["b", tree])),
        ("/approvals/3/added", json!([format!("option {sha}")])),
    ];
    for (pointer, digest) in cases {
        let mut value = example();
        *value.pointer_mut(pointer).unwrap() = digest;
        assert_schema_refusal(parse(&value), pointer);
    }
    // One character short of a git object id is not a digest.
    let mut value = example();
    value["approvals"][1]["choice"] = json!(&tree[..39]);
    parse(&value).unwrap();

    let mut row = decision_example();
    row["ruling"] = json!(format!("Pinned to {tree}."));
    assert_schema_refusal(
        DecisionRow::parse(&row.to_string(), RowOrigin::Importer),
        "decision ruling",
    );
}

fn key<T>(pattern: &'static str) -> impl Strategy<Value = T> + Clone
where
    T: FromStr + Debug,
    T::Err: Debug,
{
    pattern.prop_filter_map("matches the key grammar", |text| text.parse::<T>().ok())
}

/// Free text that sometimes holds a digest, a 40-hex run or a near miss.
fn text() -> impl Strategy<Value = String> + Clone {
    prop_oneof![
        8 => "[a-z][a-z_ ]{0,23}",
        1 => "[a-z]{0,4}[0-9a-f]{40,48}",
        1 => "sha256:[0-9a-f]{0,64}",
        1 => "[0-9a-f]{39}",
    ]
}

fn timestamp() -> impl Strategy<Value = UtcTimestamp> + Clone {
    key("20[0-9]{2}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]Z")
}

fn setting() -> impl Strategy<Value = SettingAnswer> + Clone {
    (
        key::<SettingLeaf>("[a-z][a-z0-9_]{0,8}(\\.[a-z][a-z0-9_]{0,8}){0,2}"),
        text(),
    )
        .prop_map(|(leaf, value)| SettingAnswer { leaf, value })
}

fn approval() -> impl Strategy<Value = ApprovalRow> {
    let milestone_kind = prop::sample::select(vec![
        ApprovalKind::ShipOpen,
        ApprovalKind::Accept,
        ApprovalKind::UnmetCriterion,
        ApprovalKind::Prerelease,
    ]);
    let subject = prop_oneof![
        (
            prop::sample::select(vec![ApprovalKind::Plan, ApprovalKind::Envelope]),
            key("PRV-[0-9]{4}")
        )
            .prop_map(|(kind, key)| (kind, ApprovalRef::PlanRevision(key))),
        key("ACT-[0-9]{4}").prop_map(|key| (ApprovalKind::Fork, ApprovalRef::Question(key))),
        (milestone_kind, key("MLS-[0-9]{4}"))
            .prop_map(|(kind, key)| (kind, ApprovalRef::Milestone(key))),
        key("(0|[1-9][0-9]{0,2})\\.(0|[1-9][0-9]{0,2})\\.(0|[1-9][0-9]{0,2})")
            .prop_map(|version| (ApprovalKind::Release, ApprovalRef::Version(version))),
    ];
    let by = prop_oneof![
        key("OP-[0-9]{4}").prop_map(ApprovalBy::Operator),
        setting().prop_map(ApprovalBy::Setting),
        setting().prop_map(ApprovalBy::Window),
        Just(ApprovalBy::HostMerge),
    ];
    (
        subject,
        text(),
        prop::collection::vec(text(), 0..3),
        timestamp(),
        by,
    )
        .prop_map(|((kind, subject), one, many, at, by)| {
            let fork = kind == ApprovalKind::Fork;
            let choice = if fork && !many.is_empty() {
                ApprovalChoice::Many(many.clone())
            } else {
                ApprovalChoice::One(one)
            };
            ApprovalRow {
                kind,
                subject,
                choice,
                added: fork.then_some(many),
                at,
                by,
            }
        })
}

fn seal() -> impl Strategy<Value = Seal> {
    let task_key = key::<TaskKey>("[A-Z][A-Z0-9_]{1,6}-[0-9]{4}");
    let criterion = key::<CriterionKey>("c[1-9][0-9]{0,2}");
    let outcome = prop::sample::select(vec![Outcome::Met, Outcome::Unmet, Outcome::NotAttempted]);
    let task = (
        task_key.clone(),
        prop::sample::select(vec![
            SealTaskStatus::Completed,
            SealTaskStatus::Dropped,
            SealTaskStatus::Cancelled,
        ]),
        prop::collection::vec((criterion.clone(), outcome.clone()), 0..4),
    )
        .prop_map(|(key, status, criteria)| SealTask {
            key,
            status,
            criteria,
        });
    let correction = (key("MLS-[0-9]{4}"), task_key.clone(), criterion, outcome).prop_map(
        |(milestone, task, criterion, outcome)| Correction {
            milestone,
            task,
            criterion,
            outcome,
        },
    );
    let high = prop::array::uniform6(any::<u32>()).prop_map(|n| High {
        milestone: n[0],
        batch: n[1],
        task: n[2],
        plan: n[3],
        decision: n[4],
        question: n[5],
    });
    let imported = (
        prop::option::of(key::<Version>("0\\.[0-9]\\.[0-9]")),
        prop::collection::btree_map("BAT-[0-9]{4}", prop::collection::vec(task_key, 0..3), 0..3),
    )
        .prop_filter_map(
            "matches the Batch key grammar",
            |(version, batches): (_, BTreeMap<String, Vec<TaskKey>>)| {
                let batches = batches
                    .into_iter()
                    .map(|(batch, tasks)| {
                        BatchKey::from_str(&batch).ok().map(|batch| (batch, tasks))
                    })
                    .collect::<Option<_>>()?;
                Some(Imported {
                    from: ImportedFrom::Eawf074,
                    version,
                    batches,
                })
            },
        );
    (
        key::<MilestoneKey>("MLS-[0-9]{4}"),
        key::<TrackKey>("TRK-[A-Z]{2,8}"),
        (key::<PlanRevisionKey>("PRV-[0-9]{4}"), timestamp()),
        prop::collection::vec(task, 0..4),
        prop::collection::vec(approval(), 0..6),
        prop::collection::vec(correction, 0..3),
        prop::collection::vec(key::<MilestoneKey>("MLS-[0-9]{4}"), 0..3),
        high,
        prop::option::of(imported),
    )
        .prop_map(
            |(
                milestone,
                track,
                (revision, approved_at),
                tasks,
                approvals,
                corrections,
                abandoned,
                high,
                imported,
            )| Seal {
                format: 2,
                milestone,
                track,
                plan: SealPlan {
                    revision,
                    approved_at,
                },
                tasks,
                approvals,
                corrections,
                abandoned,
                high,
                imported,
            },
        )
}

fn decision() -> impl Strategy<Value = DecisionRow> {
    let by = prop_oneof![
        key("OP-[0-9]{4}").prop_map(DecisionBy::Operator),
        setting().prop_map(DecisionBy::Setting),
    ];
    (
        key::<DecisionKey>("D[1-9][0-9]{0,3}"),
        timestamp(),
        text(),
        text(),
        prop::collection::vec(key::<DecisionKey>("D[1-9][0-9]{0,3}"), 0..3),
        by,
    )
        .prop_map(|(key, at, title, ruling, supersedes, by)| DecisionRow {
            key,
            at,
            title,
            ruling,
            supersedes,
            by,
        })
}

proptest! {
    #[test]
    fn seal_no_committed_digest_in_generated_seals(seal in seal()) {
        let json = serde_json::to_string(&seal).unwrap();
        match seal.to_pretty() {
            Ok(pretty) => {
                prop_assert!(!holds_digest(&pretty), "written seal holds a digest: {pretty}");
                prop_assert!(!holds_digest(&json));
                prop_assert_eq!(Seal::parse(&pretty).unwrap(), seal);
            }
            Err(error) => {
                prop_assert_eq!(error.code, ErrorCode::SchemaValidationFailed);
                prop_assert!(holds_digest(&json), "refused a seal without a digest: {error:?}");
            }
        }
    }

    #[test]
    fn seal_no_committed_digest_in_generated_decision_rows(row in decision()) {
        let json = serde_json::to_string(&row).unwrap();
        match row.to_line(RowOrigin::Hub) {
            Ok(line) => {
                prop_assert!(!holds_digest(&line), "written row holds a digest: {line}");
                prop_assert!(!holds_digest(&json));
                prop_assert_eq!(DecisionRow::parse(&line, RowOrigin::Hub).unwrap(), row);
            }
            Err(error) => {
                prop_assert_eq!(error.code, ErrorCode::SchemaValidationFailed);
                prop_assert!(holds_digest(&json), "refused a row without a digest: {error:?}");
            }
        }
    }
}

/// A valid `ref` per kind.
const KIND_REFS: [(&str, &str); 8] = [
    ("plan", "PRV-0031"),
    ("envelope", "PRV-0032"),
    ("fork", "ACT-0044"),
    ("ship_open", "MLS-0012"),
    ("accept", "MLS-0011"),
    ("unmet_criterion", "MLS-0011"),
    ("prerelease", "MLS-0011"),
    ("release", "0.3.0"),
];

fn with_approval(row: &Value) -> Result<Seal, DomainError> {
    let mut value = example();
    value["approvals"] = json!([row]);
    parse(&value)
}

fn row(kind: &str, subject: &str) -> Value {
    json!({"kind": kind, "ref": subject, "choice": "approve", "at": "2027-01-16T17:03:11Z", "by": "operator:OP-0001"})
}

#[test]
fn seal_approval_row_sets_admit_exactly_eight_kinds() {
    for (kind, subject) in KIND_REFS {
        let seal = with_approval(&row(kind, subject)).unwrap();
        let parsed = &seal.approvals[0];
        assert_eq!(parsed.kind.as_str(), kind);
        assert_eq!(serde_json::to_value(parsed.kind).unwrap(), json!(kind));
        assert_eq!(parsed.subject.to_string(), subject);
    }
    for kind in ["scope_change", "approve", "Accept", "unmet", ""] {
        assert_schema_refusal(with_approval(&row(kind, "MLS-0011")), kind);
    }
}

#[test]
fn seal_approval_row_sets_admit_exactly_four_by_forms() {
    let admitted = [
        (
            "operator:OP-0001",
            ApprovalBy::Operator("OP-0001".parse().unwrap()),
        ),
        (
            "setting:approvals.accept=auto_when_green",
            ApprovalBy::Setting(SettingAnswer {
                leaf: "approvals.accept".parse().unwrap(),
                value: "auto_when_green".to_owned(),
            }),
        ),
        (
            "window:approvals.forks=recommended_after",
            ApprovalBy::Window(SettingAnswer {
                leaf: "approvals.forks".parse().unwrap(),
                value: "recommended_after".to_owned(),
            }),
        ),
        ("host:merge", ApprovalBy::HostMerge),
    ];
    for (by, expected) in admitted {
        let mut approval = row("accept", "MLS-0011");
        approval["by"] = json!(by);
        let seal = with_approval(&approval).unwrap();
        assert_eq!(seal.approvals[0].by, expected);
        assert_eq!(seal.approvals[0].by.to_string(), by);
    }
    for by in [
        "operator",
        "operator:",
        "operator:alice",
        "host:squash",
        "host",
        "setting:approvals.accept",
        "setting:approvals.accept=",
        "setting:Approvals=auto",
        "window:=auto",
        "policy:approvals.accept=auto",
        "",
    ] {
        let mut approval = row("accept", "MLS-0011");
        approval["by"] = json!(by);
        assert_schema_refusal(with_approval(&approval), by);
    }
}

#[test]
fn seal_approval_row_sets_ref_agrees_with_kind() {
    let refs = [
        "PRV-0031", "ACT-0044", "MLS-0011", "0.3.0", "ABC-0141", "v0.3",
    ];
    for (kind, admitted) in KIND_REFS {
        for subject in refs {
            let same_form = admitted.split('-').next() == subject.split('-').next();
            let result = with_approval(&row(kind, subject));
            if same_form {
                result.unwrap();
            } else {
                assert_schema_refusal(result, &format!("{kind} {subject}"));
            }
        }
    }
}

#[test]
fn seal_approval_row_sets_refuse_fork_fields_elsewhere() {
    let mut fork = row("fork", "ACT-0044");
    fork["choice"] = json!(["a", "b"]);
    fork["added"] = json!(["c"]);
    let seal = with_approval(&fork).unwrap();
    assert_eq!(
        seal.approvals[0].choice,
        ApprovalChoice::Many(vec!["a".to_owned(), "b".to_owned()])
    );
    with_approval(&row("fork", "ACT-0044")).unwrap();

    for (kind, subject) in KIND_REFS.into_iter().filter(|(kind, _)| *kind != "fork") {
        let mut many = row(kind, subject);
        many["choice"] = json!(["approve"]);
        assert_schema_refusal(with_approval(&many), &format!("{kind} array choice"));
        let mut added = row(kind, subject);
        added["added"] = json!([]);
        assert_schema_refusal(with_approval(&added), &format!("{kind} added"));
    }

    // The write side refuses the same rows a typed value can still form.
    let mut seal = Seal::parse(SEAL_EXAMPLE).unwrap();
    seal.approvals[2].choice = ApprovalChoice::Many(vec!["approve".to_owned()]);
    assert_schema_refusal(seal.to_pretty(), "typed plan row with an array choice");
    let mut seal = Seal::parse(SEAL_EXAMPLE).unwrap();
    seal.approvals[0].subject = ApprovalRef::Question(QuestionKey::from_str("ACT-0001").unwrap());
    assert_schema_refusal(seal.to_pretty(), "typed accept row with a question ref");
}

fn decision_with(field: &str, value: Value) -> String {
    let mut row = decision_example();
    row[field] = value;
    row.to_string()
}

fn assert_ruling_refusal<T: Debug>(result: Result<T, DomainError>, code: ErrorCode, message: &str) {
    let error = result.as_ref().err();
    assert_eq!(error.map(|error| error.code), Some(code), "{result:?}");
    assert_eq!(error.map(|error| error.message.as_str()), Some(message));
    assert_eq!(
        error.and_then(|error| error.entity_ref.as_deref()),
        Some("D17")
    );
    assert_eq!(code.exit(), Some(ExitCode::ValidationError));
}

#[test]
fn decision_row_rules_round_trip_spec_example() {
    let text: Value = serde_json::from_str(DECISION_EXAMPLE).unwrap();
    assert_eq!(text, decision_example());
    let row = DecisionRow::parse(DECISION_EXAMPLE, RowOrigin::Hub).unwrap();
    assert_eq!(row.key.as_str(), "D17");
    assert_eq!(row.to_line(RowOrigin::Hub).unwrap(), DECISION_EXAMPLE);
}

#[test]
fn decision_row_rules_cap_the_ruling_at_1000_characters() {
    for origin in [RowOrigin::Hub, RowOrigin::Importer] {
        let long = decision_with("ruling", json!("r".repeat(1_001)));
        assert_ruling_refusal(
            DecisionRow::parse(&long, origin),
            ErrorCode::RulingTooLong,
            "ruling_too_long: D17 1001 characters",
        );
        DecisionRow::parse(&decision_with("ruling", json!("r".repeat(1_000))), origin).unwrap();
        // Characters, not bytes: 1,000 two-byte characters fit.
        DecisionRow::parse(&decision_with("ruling", json!("é".repeat(1_000))), origin).unwrap();
    }
}

#[test]
fn decision_row_rules_admit_an_empty_ruling_only_from_the_importer() {
    let empty = decision_with("ruling", json!(""));
    let row = DecisionRow::parse(&empty, RowOrigin::Importer).unwrap();
    assert_eq!(row.ruling, "");
    assert_ruling_refusal(
        DecisionRow::parse(&empty, RowOrigin::Hub),
        ErrorCode::RulingEmpty,
        "ruling_empty: D17",
    );
    assert_ruling_refusal(
        row.to_line(RowOrigin::Hub),
        ErrorCode::RulingEmpty,
        "ruling_empty: D17",
    );
}

#[test]
fn decision_row_rules_cap_the_title_at_72_characters() {
    for origin in [RowOrigin::Hub, RowOrigin::Importer] {
        let long = decision_with("title", json!("t".repeat(73)));
        assert_schema_refusal(DecisionRow::parse(&long, origin), "73-character title");
        DecisionRow::parse(&decision_with("title", json!("t".repeat(72))), origin).unwrap();
        DecisionRow::parse(&decision_with("title", json!("é".repeat(72))), origin).unwrap();
    }
}

#[test]
fn decision_row_rules_admit_bare_operator_only_from_the_importer() {
    let bare = decision_with("by", json!("operator"));
    let row = DecisionRow::parse(&bare, RowOrigin::Importer).unwrap();
    assert_eq!(row.by, DecisionBy::LegacyOperator);
    assert_schema_refusal(
        DecisionRow::parse(&bare, RowOrigin::Hub),
        "hub bare operator",
    );

    for origin in [RowOrigin::Hub, RowOrigin::Importer] {
        for by in ["operator:OP-0001", "setting:approvals.decisions=auto"] {
            DecisionRow::parse(&decision_with("by", json!(by)), origin).unwrap();
        }
        for by in [
            "window:approvals.forks=recommended_after",
            "host:merge",
            "operator:alice",
            "",
        ] {
            assert_schema_refusal(
                DecisionRow::parse(&decision_with("by", json!(by)), origin),
                by,
            );
        }
    }
    let typed = DecisionRow {
        by: DecisionBy::Operator(OperatorKey::from_str("OP-0002").unwrap()),
        ..row
    };
    assert!(
        typed
            .to_line(RowOrigin::Hub)
            .unwrap()
            .ends_with(r#""by": "operator:OP-0002"}"#)
    );
}

#[test]
fn decision_row_rules_refuse_a_format_field() {
    for origin in [RowOrigin::Hub, RowOrigin::Importer] {
        assert_schema_refusal(
            DecisionRow::parse(&decision_with("format", json!(2)), origin),
            "format field",
        );
        assert_schema_refusal(
            DecisionRow::parse(&decision_with("digest", json!("x")), origin),
            "digest field",
        );
    }
    let supersedes = decision_with("supersedes", json!(["D9", "sha256:00"]));
    assert_schema_refusal(
        DecisionRow::parse(&supersedes, RowOrigin::Hub),
        "supersedes form",
    );
}
