//! The local entity rows: the Task row's kind and origin rule, its write
//! claim paths and closed fields, and the other rows' closed field sets,
//! with the derived Milestone statuses never stored.

use std::collections::BTreeSet;

use eawf_model::keys::{CriterionKey, Digest};
use eawf_model::kind::{DeclaredKind, TaskKind};
use eawf_model::rows::{
    BatchRow, CriterionEvidence, DerivedMilestoneStatus, MilestoneRow, PlanRevisionRow, RepoPath,
    RepoPathRule, StoredMilestoneStatus, TaskCriterion, TaskRow, TrackRow,
};
use eawf_model::status::{Lifecycle, MilestoneStatus, TaskStatus};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn with(mut value: Value, key: &str, field: Value) -> Value {
    value[key] = field;
    value
}

fn without(mut value: Value, key: &str) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.remove(key);
    }
    value
}

/// Asserts that `value` is refused by `T`'s deserializer as data, not as
/// malformed JSON.
fn assert_refused<T: DeserializeOwned + std::fmt::Debug>(value: Value) {
    let result = serde_json::from_value::<T>(value.clone());
    assert!(
        matches!(&result, Err(error) if error.is_data()),
        "{value}: {result:?}"
    );
}

/// Parses `value` as `T`, asserts it writes back the same JSON object and
/// that the object holds exactly `fields`, then returns the parsed row.
fn round_trip<T>(value: &Value, fields: &[&str]) -> Result<T, serde_json::Error>
where
    T: DeserializeOwned + Serialize + PartialEq + std::fmt::Debug,
{
    let row: T = serde_json::from_value(value.clone())?;
    let written = serde_json::to_value(&row)?;
    assert_eq!(&written, value);
    let keys: Option<BTreeSet<&str>> = written
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect());
    assert_eq!(keys, Some(fields.iter().copied().collect()));
    assert_eq!(serde_json::from_value::<T>(written.clone())?, row);
    Ok(row)
}

/// Asserts that `T` refuses `value` with an unknown field added and with
/// each of `fields` removed.
fn assert_closed<T: DeserializeOwned + std::fmt::Debug>(value: &Value, fields: &[&str]) {
    assert_refused::<T>(with(value.clone(), "extra", json!(1)));
    for field in fields {
        assert_refused::<T>(without(value.clone(), field));
    }
}

const TASK_FIELDS: [&str; 8] = [
    "key",
    "title",
    "kind",
    "origin",
    "intent",
    "criteria",
    "write_claims",
    "status",
];

fn task_row() -> Value {
    json!({
        "key": "ABC-0001",
        "title": "Add the parser",
        "kind": "fix",
        "origin": null,
        "intent": "Parse the input once at the boundary.",
        "criteria": [
            {"id": "c1", "text": "the parser refuses an empty input"},
            {"id": "c2", "text": "the parser accepts one record"},
        ],
        "write_claims": ["crates/parser/", "crates/parser/src/lib.rs"],
        "status": "PLANNED",
    })
}

#[test]
fn entity_rows_task_parses_with_kind_or_with_origin_legacy() {
    let row: TaskRow = round_trip(&task_row(), &TASK_FIELDS).unwrap();
    assert_eq!(row.key.as_str(), "ABC-0001");
    assert_eq!(row.kind, DeclaredKind::Kind(TaskKind::Fix));
    assert_eq!(row.status, TaskStatus::Planned);
    assert_eq!(
        row.criteria,
        vec![
            TaskCriterion {
                id: "c1".parse().unwrap(),
                text: "the parser refuses an empty input".to_owned(),
                gate_ids: Vec::new(),
            },
            TaskCriterion {
                id: "c2".parse().unwrap(),
                text: "the parser accepts one record".to_owned(),
                gate_ids: Vec::new(),
            },
        ]
    );
    assert_eq!(
        row.write_claims
            .iter()
            .map(RepoPath::as_str)
            .collect::<Vec<_>>(),
        ["crates/parser/", "crates/parser/src/lib.rs"]
    );

    for kind in TaskKind::ALL {
        let value = with(task_row(), "kind", json!(kind.as_str()));
        let row: TaskRow = round_trip(&value, &TASK_FIELDS).unwrap();
        assert_eq!(row.kind, DeclaredKind::Kind(kind));
    }

    let legacy = with(
        with(task_row(), "kind", Value::Null),
        "origin",
        json!("legacy"),
    );
    let row: TaskRow = round_trip(&legacy, &TASK_FIELDS).unwrap();
    assert_eq!(row.kind, DeclaredKind::Legacy);

    // An omitted optional field reads as absent, so a legacy row may leave
    // `kind` out and a new row may leave `origin` out.
    let row: TaskRow = serde_json::from_value(without(legacy, "kind")).unwrap();
    assert_eq!(row.kind, DeclaredKind::Legacy);
    let row: TaskRow = serde_json::from_value(without(task_row(), "origin")).unwrap();
    assert_eq!(row.kind, DeclaredKind::Kind(TaskKind::Fix));

    // Empty criteria and claim lists are rows too: a draft has none yet.
    let empty = with(
        with(task_row(), "criteria", json!([])),
        "write_claims",
        json!([]),
    );
    let row: TaskRow = round_trip(&empty, &TASK_FIELDS).unwrap();
    assert!(row.criteria.is_empty() && row.write_claims.is_empty());
}

#[test]
fn entity_rows_task_refuses_both_kind_and_origin_and_neither() {
    let both = with(task_row(), "origin", json!("legacy"));
    assert_refused::<TaskRow>(both);

    let neither = with(task_row(), "kind", Value::Null);
    assert_refused::<TaskRow>(neither.clone());
    assert_refused::<TaskRow>(without(without(neither, "kind"), "origin"));

    for kind in ["bugfix", "Feature", ""] {
        assert_refused::<TaskRow>(with(task_row(), "kind", json!(kind)));
    }
    for origin in ["Legacy", "imported", ""] {
        let value = with(
            with(task_row(), "kind", Value::Null),
            "origin",
            json!(origin),
        );
        assert_refused::<TaskRow>(value);
    }
}

#[test]
fn entity_rows_task_write_claims_refuse_paths_leaving_the_repository() {
    let refused = [
        ("", RepoPathRule::Empty),
        ("/", RepoPathRule::Absolute),
        ("/etc/passwd", RepoPathRule::Absolute),
        ("C:/repo/file.rs", RepoPathRule::DrivePath),
        ("c:file.rs", RepoPathRule::DrivePath),
        ("C:\\repo\\file.rs", RepoPathRule::DrivePath),
        ("..", RepoPathRule::ParentSegment),
        ("../outside/", RepoPathRule::ParentSegment),
        ("crates/../../outside", RepoPathRule::ParentSegment),
        ("crates/model/..", RepoPathRule::ParentSegment),
        ("crates\\model\\src", RepoPathRule::Backslash),
        ("crates/model\\src/", RepoPathRule::Backslash),
    ];
    for (path, rule) in refused {
        let error = path.parse::<RepoPath>().unwrap_err();
        assert_eq!((error.rule, error.value.as_str()), (rule, path));
        let value = with(task_row(), "write_claims", json!(["crates/ok/", path]));
        assert_refused::<TaskRow>(value);
    }

    for path in [
        "a",
        "crates/",
        "crates/model/src/rows.rs",
        ".github/workflows/",
        "a..b/c.rs",
        "...",
        "dir:name/file",
    ] {
        assert_eq!(path.parse::<RepoPath>().unwrap().as_str(), path);
    }
    assert_refused::<TaskRow>(with(task_row(), "write_claims", json!("crates/")));
    assert_refused::<TaskRow>(with(task_row(), "write_claims", json!([1])));
}

#[test]
fn entity_rows_task_status_admits_only_the_ten_task_statuses() {
    assert_eq!(TaskStatus::ALL.len(), 10);
    for status in TaskStatus::ALL {
        let value = with(task_row(), "status", json!(status.as_str()));
        let row: TaskRow = round_trip(&value, &TASK_FIELDS).unwrap();
        assert_eq!(row.status, *status);
    }
    for status in [
        "planned",
        "MERGING",
        "ACCEPTED",
        "READY_TO_MERGE",
        "QUEUED",
        "",
    ] {
        assert_refused::<TaskRow>(with(task_row(), "status", json!(status)));
    }
}

#[test]
fn entity_rows_task_criteria_items_are_id_and_text() {
    for id in ["C1", "c0", "c01", "1", "c", "c-1", ""] {
        let value = with(
            task_row(),
            "criteria",
            json!([{"id": id, "text": "a criterion"}]),
        );
        assert_refused::<TaskRow>(value);
    }
    let item = json!({"id": "c12", "text": "a criterion"});
    let criterion: TaskCriterion = round_trip(&item, &["id", "text"]).unwrap();
    assert_eq!(criterion.id, "c12".parse::<CriterionKey>().unwrap());
    assert_closed::<TaskCriterion>(&item, &["id", "text"]);
    assert_refused::<TaskRow>(with(
        task_row(),
        "criteria",
        json!([{"id": "c1", "text": "a criterion", "outcome": "met"}]),
    ));
    assert_refused::<TaskRow>(with(task_row(), "criteria", json!(["c1"])));
}

#[test]
fn entity_rows_task_refuses_an_unknown_field() {
    assert_refused::<TaskRow>(with(task_row(), "extra", json!(1)));
    assert_refused::<TaskRow>(with(task_row(), "landed_commit", json!("abc")));
    for field in [
        "key",
        "title",
        "intent",
        "criteria",
        "write_claims",
        "status",
    ] {
        assert_refused::<TaskRow>(without(task_row(), field));
    }
    assert_refused::<TaskRow>(with(task_row(), "key", json!("abc-0001")));
}

#[test]
fn entity_rows_closed_round_trip_with_exactly_the_described_fields() {
    let track = json!({"key": "TRK-CORE", "name": "Core", "status": "ACTIVE"});
    let fields = ["key", "name", "status"];
    let row: TrackRow = round_trip(&track, &fields).unwrap();
    assert_eq!(row.key.as_str(), "TRK-CORE");
    assert_closed::<TrackRow>(&track, &fields);

    let milestone = json!({
        "key": "MLS-0001",
        "track": "TRK-CORE",
        "title": "Ship the parser",
        "description": "The parser and its tests.",
        "status": "PLANNED",
    });
    let fields = ["key", "track", "title", "description", "status"];
    let row: MilestoneRow = round_trip(&milestone, &fields).unwrap();
    assert_eq!(MilestoneStatus::from(row.status), MilestoneStatus::Planned);
    assert_closed::<MilestoneRow>(&milestone, &fields);

    let batch = json!({"key": "BAT-0001", "milestone": "MLS-0001", "status": "READY_TO_MERGE"});
    let fields = ["key", "milestone", "status"];
    let row: BatchRow = round_trip(&batch, &fields).unwrap();
    assert_eq!(row.milestone.as_str(), "MLS-0001");
    assert_closed::<BatchRow>(&batch, &fields);

    let plan = json!({
        "key": "PRV-0001",
        "milestone": "MLS-0001",
        "status": "APPLIED",
        "body": {"blob": DIGEST, "bytes": 0},
    });
    let fields = ["key", "milestone", "status", "body"];
    let row: PlanRevisionRow = round_trip(&plan, &fields).unwrap();
    assert_eq!(row.body.blob, DIGEST.parse::<Digest>().unwrap());
    assert_eq!(row.body.bytes, 0);
    assert_closed::<PlanRevisionRow>(&plan, &fields);
    let max = with(
        plan.clone(),
        "body",
        json!({"blob": DIGEST, "bytes": u64::MAX}),
    );
    let row: PlanRevisionRow = round_trip(&max, &fields).unwrap();
    assert_eq!(row.body.bytes, u64::MAX);
    let body = &plan["body"];
    assert_closed::<eawf_model::rows::BlobRef>(body, &["blob", "bytes"]);
    for bytes in [json!(-1), json!(1.5), json!("12")] {
        let value = with(
            plan.clone(),
            "body",
            json!({"blob": DIGEST, "bytes": bytes}),
        );
        assert_refused::<PlanRevisionRow>(value);
    }
    assert_refused::<PlanRevisionRow>(with(plan, "body", json!(DIGEST)));

    let evidence = json!({
        "task": "ABC-0001",
        "criterion": "c1",
        "path": ".ea/local/evidence/c1.log",
        "sha256": DIGEST,
    });
    let fields = ["task", "criterion", "path", "sha256"];
    let row: CriterionEvidence = round_trip(&evidence, &fields).unwrap();
    assert_eq!(row.path.as_str(), ".ea/local/evidence/c1.log");
    assert_closed::<CriterionEvidence>(&evidence, &fields);
    assert_refused::<CriterionEvidence>(with(evidence.clone(), "criterion", json!("C1")));
    assert_refused::<CriterionEvidence>(with(evidence, "path", json!("../c1.log")));
}

#[test]
fn entity_rows_closed_milestone_stores_no_derived_status() {
    let milestone = json!({
        "key": "MLS-0001",
        "track": "TRK-CORE",
        "title": "Ship the parser",
        "description": "",
        "status": "PLANNED",
    });
    let fields = ["key", "track", "title", "description", "status"];
    for status in [
        MilestoneStatus::Planned,
        MilestoneStatus::Active,
        MilestoneStatus::Cancelled,
        MilestoneStatus::Sealed,
    ] {
        let value = with(milestone.clone(), "status", json!(status.as_str()));
        let row: MilestoneRow = round_trip(&value, &fields).unwrap();
        assert_eq!(MilestoneStatus::from(row.status), status);
        assert_eq!(
            StoredMilestoneStatus::try_from(status).map(MilestoneStatus::from),
            Ok(status)
        );
    }
    for status in [MilestoneStatus::Accepted, MilestoneStatus::Released] {
        assert_eq!(
            StoredMilestoneStatus::try_from(status),
            Err(DerivedMilestoneStatus(status))
        );
        assert_refused::<MilestoneRow>(with(milestone.clone(), "status", json!(status.as_str())));
    }
    for status in ["planned", "RETIRED", "MERGING", ""] {
        assert_refused::<MilestoneRow>(with(milestone.clone(), "status", json!(status)));
    }
}

#[test]
fn entity_rows_closed_criterion_evidence_refuses_a_sha256_outside_the_digest_grammar() {
    let evidence = json!({
        "task": "ABC-0001",
        "criterion": "c1",
        "path": "target/evidence/c1.log",
        "sha256": DIGEST,
    });
    let hex = DIGEST.trim_start_matches("sha256:");
    let refused = [
        hex.to_owned(),
        format!("sha256:{}", hex.to_uppercase()),
        format!("sha256:{}", &hex[1..]),
        format!("sha256:{hex}0"),
        format!("sha1:{hex}"),
        format!("SHA256:{hex}"),
        format!("sha256:{}g", &hex[1..]),
        "sha256:".to_owned(),
        String::new(),
    ];
    for digest in refused {
        assert_refused::<CriterionEvidence>(with(evidence.clone(), "sha256", json!(digest)));
        let plan = json!({
            "key": "PRV-0001",
            "milestone": "MLS-0001",
            "status": "DRAFT",
            "body": {"blob": digest, "bytes": 1},
        });
        assert_refused::<PlanRevisionRow>(plan);
    }
    assert_refused::<CriterionEvidence>(with(evidence, "sha256", json!(1)));
}

/// Parses `line` as `T` and asserts it writes back the same bytes.
fn assert_same_bytes<T: DeserializeOwned + Serialize>(line: &str) {
    let written = serde_json::from_str::<T>(line).and_then(|row| serde_json::to_string(&row));
    assert!(
        matches!(&written, Ok(written) if written == line),
        "{line}: {written:?}"
    );
}

#[test]
fn entity_rows_without_the_plan_fields_keep_their_bytes() {
    assert_same_bytes::<TaskRow>(concat!(
        r#"{"key":"ABC-0001","title":"t","kind":"fix","origin":null,"intent":"i","#,
        r#""criteria":[{"id":"c1","text":"x"}],"write_claims":["a/"],"status":"DRAFT"}"#
    ));
    assert_same_bytes::<TaskRow>(concat!(
        r#"{"key":"ABC-0001","title":"t","kind":null,"origin":"legacy","intent":"i","#,
        r#""criteria":[],"write_claims":[],"effort_bucket":"M","status":"PLANNED"}"#
    ));
    assert_same_bytes::<TaskCriterion>(r#"{"id":"c1","text":"x"}"#);
    assert_same_bytes::<BatchRow>(
        r#"{"key":"BAT-0001","milestone":"MLS-0001","status":"PLANNED"}"#,
    );
    assert_same_bytes::<MilestoneRow>(concat!(
        r#"{"key":"MLS-0001","track":"TRK-CORE","title":"t","description":"","#,
        r#""status":"PLANNED"}"#
    ));
}

/// A Task row with every field a plan sets.
fn planned_task_row() -> Value {
    let mut row = task_row();
    row["criteria"] = json!([{"id": "c1", "text": "x", "gate_ids": ["G-01"]}]);
    row["batch"] = json!("BAT-0001");
    row["depends_on"] = json!(["ABC-0002", "ABC-0003"]);
    row["gates"] = json!([{"id": "G-01", "argv": ["just", "test", "a b"]}]);
    row["exclusive"] = json!(true);
    row
}

#[test]
fn entity_rows_with_the_plan_fields_round_trip() {
    let mut fields = TASK_FIELDS.to_vec();
    fields.extend(["batch", "depends_on", "gates", "exclusive"]);
    let row: TaskRow = round_trip(&planned_task_row(), &fields).unwrap();
    assert_eq!(row.batch.unwrap().as_str(), "BAT-0001");
    assert_eq!(row.depends_on.len(), 2);
    assert_eq!(row.gates[0].argv.as_slice(), ["just", "test", "a b"]);
    assert!(row.exclusive);
    assert_eq!(row.criteria[0].gate_ids, ["G-01"]);

    let batch = json!({
        "key": "BAT-0001", "milestone": "MLS-0001", "status": "PLANNED", "title": "Parse",
    });
    let row: BatchRow = round_trip(&batch, &["key", "milestone", "status", "title"]).unwrap();
    assert_eq!(row.title.as_deref(), Some("Parse"));
    assert_refused::<BatchRow>(with(batch, "extra", json!(1)));

    let mut fields = vec!["key", "track", "title", "description", "status"];
    fields.extend(["branch", "base"]);
    for width in [40, 64] {
        let milestone = json!({
            "key": "MLS-0001",
            "track": "TRK-CORE",
            "title": "t",
            "description": "",
            "status": "ACTIVE",
            "branch": "feature/parser",
            "base": "a".repeat(width),
        });
        let row: MilestoneRow = round_trip(&milestone, &fields).unwrap();
        assert_eq!(row.branch.as_deref(), Some("feature/parser"));
        assert_refused::<MilestoneRow>(with(milestone, "extra", json!(1)));
    }
}

#[test]
fn entity_rows_refuse_malformed_plan_fields() {
    for (field, value) in [
        ("extra", json!(1)),
        ("batch", json!("BAT-1")),
        ("batch", json!("bat-0001")),
        ("depends_on", json!(["ABC-0002", "ABC-3"])),
        ("depends_on", json!("ABC-0002")),
        ("gates", json!([{"id": "G-01", "argv": []}])),
        ("gates", json!([{"id": "G-01"}])),
        ("gates", json!([{"argv": ["just"]}])),
        (
            "gates",
            json!([{"id": "G-01", "argv": ["just"], "cwd": "a"}]),
        ),
        ("exclusive", json!("yes")),
    ] {
        assert_refused::<TaskRow>(with(planned_task_row(), field, value));
    }
    let criterion = json!({"id": "c1", "text": "x", "gate_ids": "G-01"});
    assert_refused::<TaskCriterion>(criterion);
    let milestone = json!({
        "key": "MLS-0001", "track": "TRK-CORE", "title": "t", "description": "",
        "status": "ACTIVE", "branch": "main",
    });
    for base in [
        "a".repeat(39),
        "a".repeat(41),
        "A".repeat(40),
        String::new(),
    ] {
        assert_refused::<MilestoneRow>(with(milestone.clone(), "base", json!(base)));
    }
}
