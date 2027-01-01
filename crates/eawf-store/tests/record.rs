//! The closed record envelope and payloads, their byte-identical round
//! trip, the record id and the refusal of path traversal.

use std::fs;
use std::path::Path;

use eawf_layout::Instance;
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{CriterionKey, Digest, MilestoneKey, ProjectCode, RunKey, TaskKey};
use eawf_model::rows::{BlobRef, RepoPathError, RepoPathRule};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle, RunStatus, TaskStatus};
use eawf_store::error::StoreError;
use eawf_store::record::{
    Body, CriterionEvidence, Kind, MilestoneSealed, Payload, Record, RunStatusSet, SegmentOpen,
    StreamName, TaskStatusSet, UtcMillis, WriterInfo,
};
use eawf_store::relpath::{RelPath, RelPathError};
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{Value, json};

const HEX: &str = "9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b";

/// A `criterion.evidence` line in envelope order, the fixture of the
/// pinned id.
const EVIDENCE_LINE: &str = concat!(
    r#"{"seq":7,"prev":null,"at":"2027-01-14T09:12:40.118Z","kind":"criterion.evidence","#,
    r#""actor":"hub","repo":"ABC","data":{"task":"ABC-0141","criterion":"c1","path":"src/a.rs","#,
    r#""sha256":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b"}}"#
);

/// The id of [`EVIDENCE_LINE`], computed outside Rust with Python's
/// `json.dumps(sort_keys=True, ensure_ascii=False, separators=(",", ":"))`
/// over the envelope without `seq` and `prev`.
const EVIDENCE_ID: &str = "sha256:8e4b6e46790fdef0ec240c8ede23fb7cd69ac6855a4f33c6aabfbe0ca8ef4d89";

/// The same record with `actor` set to [`ESCAPED_ACTOR`], computed the same way.
const ESCAPED_ID: &str = "sha256:da40dcb60e012f28026a2c255b771afc81feb69a93447c818ee8ef6dc9ee67cb";

/// Non-ASCII text and every escape class canonical JSON writes.
const ESCAPED_ACTOR: &str = "h\u{e9}\u{20ac}\"\\\n\u{1}";

fn digest() -> String {
    format!("sha256:{HEX}")
}

/// A valid envelope as a JSON object, `data` and `kind` supplied.
fn envelope(kind: &str, data: Value) -> Value {
    json!({
        "seq": 7,
        "prev": digest(),
        "at": "2027-01-14T09:12:40.118Z",
        "kind": kind,
        "actor": "hub",
        "repo": "ABC",
        "data": data,
    })
}

fn evidence_data(path: &str) -> Value {
    json!({"task": "ABC-0141", "criterion": "c1", "path": path, "sha256": digest()})
}

fn parse(value: &Value) -> Result<Record, StoreError> {
    Record::parse_line(&value.to_string())
}

/// Asserts `result` is a schema refusal naming `seq` and `field`.
fn assert_refused(result: Result<Record, StoreError>, seq: Option<u64>, field: Option<&str>) {
    let error = result.err();
    let code = error.as_ref().map(StoreError::code);
    assert_eq!(code, Some(ErrorCode::SchemaValidationFailed), "{error:?}");
    assert_eq!(
        code.and_then(ErrorCode::exit),
        Some(ExitCode::ValidationError)
    );
    let named = if let Some(StoreError::Record { seq, field, .. }) = &error {
        Some((*seq, field.as_deref()))
    } else {
        None
    };
    assert_eq!(named, Some((seq, field)), "{error:?}");
}

// CR-1045-1: the closed envelope.

#[test]
fn record_parse_closed_accepts_the_full_envelope() {
    let record = parse(&envelope("criterion.evidence", evidence_data("src/a.rs"))).unwrap();
    assert_eq!(record.seq, 7);
    assert_eq!(record.prev, Some(digest().parse().unwrap()));
    assert_eq!(record.at.as_str(), "2027-01-14T09:12:40.118Z");
    assert_eq!(record.actor, "hub");
    assert_eq!(record.repo.as_str(), "ABC");
    let cited = if let Payload::Inline(Body::CriterionEvidence(evidence)) = &record.payload {
        Some((evidence.task.as_str(), evidence.path.as_str()))
    } else {
        None
    };
    assert_eq!(cited, Some(("ABC-0141", "src/a.rs")));
}

#[test]
fn record_parse_closed_accepts_null_prev_and_seq_bounds() {
    for seq in [0, 1, u64::MAX] {
        let mut value = envelope(
            "task.status",
            json!({"task": "ABC-0141", "status": "RUNNING"}),
        );
        value["prev"] = Value::Null;
        value["seq"] = json!(seq);
        let record = parse(&value).unwrap();
        assert_eq!(record.prev, None);
        assert_eq!(record.seq, seq);
    }
}

#[test]
fn record_parse_closed_refuses_each_missing_envelope_field() {
    for field in ["seq", "prev", "at", "kind", "actor", "repo", "data"] {
        let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
        value.as_object_mut().unwrap().remove(field);
        let seq = (field != "seq").then_some(7);
        assert_refused(parse(&value), seq, Some(field));
    }
}

#[test]
fn record_parse_closed_refuses_an_extra_envelope_field() {
    let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
    value["id"] = json!(EVIDENCE_ID);
    assert_refused(parse(&value), Some(7), Some("id"));
}

#[test]
fn record_parse_closed_refuses_an_unknown_kind() {
    for kind in ["task.closed", "", "SEGMENT.OPEN", "segment.open "] {
        assert_refused(
            parse(&envelope(kind, evidence_data("src/a.rs"))),
            Some(7),
            Some("kind"),
        );
    }
}

#[test]
fn record_parse_closed_refuses_an_unknown_data_field() {
    let mut data = evidence_data("src/a.rs");
    data["note"] = json!("extra");
    assert_refused(
        parse(&envelope("criterion.evidence", data)),
        Some(7),
        Some("data.note"),
    );
    let data = json!({
        "stream": "state", "segment": "1", "prev_segment_head": null, "format": 2,
        "writer": {"version": "0.1.0-dev.1", "instance": "dev", "host": "x"},
    });
    assert_refused(
        parse(&envelope("segment.open", data)),
        Some(7),
        Some("data.writer.host"),
    );
}

#[test]
fn record_parse_closed_refuses_a_missing_or_mistyped_data_field() {
    let mut data = evidence_data("src/a.rs");
    data.as_object_mut().unwrap().remove("sha256");
    assert_refused(
        parse(&envelope("criterion.evidence", data)),
        Some(7),
        Some("data.sha256"),
    );
    let data = json!({"milestone": "MLS-0012", "seal_sha256": digest(), "log_seq": -1});
    assert_refused(
        parse(&envelope("milestone.sealed", data)),
        Some(7),
        Some("data.log_seq"),
    );
    // A nullable payload field must still be present.
    let data = json!({"stream": "run", "segment": "2027-01", "format": 2,
        "writer": {"version": "0.1.0-dev.1", "instance": "default"}});
    assert_refused(
        parse(&envelope("segment.open", data)),
        Some(7),
        Some("data.prev_segment_head"),
    );
    assert_refused(
        parse(&envelope("task.status", json!([]))),
        Some(7),
        Some("data"),
    );
}

#[test]
fn record_parse_closed_refuses_a_prev_outside_the_digest_form() {
    let bad = [
        json!(format!("sha256:{}", HEX.to_uppercase())),
        json!(format!("sha256:{}", &HEX[1..])),
        json!(format!("sha256:{HEX}0")),
        json!(format!("sha1:{HEX}")),
        json!(HEX),
        json!(""),
        json!(0),
    ];
    for prev in bad {
        let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
        value["prev"] = prev;
        assert_refused(parse(&value), Some(7), Some("prev"));
    }
}

#[test]
fn record_parse_closed_refuses_an_at_outside_utc_milliseconds() {
    let bad = [
        "2027-01-14T09:12:40Z",
        "2027-01-14T09:12:40.11Z",
        "2027-01-14T09:12:40.1180Z",
        "2027-01-14T09:12:40.118+00:00",
        "2027-01-14 09:12:40.118Z",
        "2027-13-14T09:12:40.118Z",
        "2027-01-00T09:12:40.118Z",
        "2027-01-14T24:12:40.118Z",
        "2027-01-14T09:12:40.118z",
        "",
    ];
    for at in bad {
        let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
        value["at"] = json!(at);
        assert_refused(parse(&value), Some(7), Some("at"));
    }
    assert!(UtcMillis::try_from("2027-01-14T23:59:60.999Z".to_owned()).is_ok());
}

#[test]
fn record_parse_closed_refuses_a_bad_repo_and_a_line_that_is_not_an_envelope() {
    let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
    value["repo"] = json!("abc");
    assert_refused(parse(&value), Some(7), Some("repo"));
    let mut value = envelope("criterion.evidence", evidence_data("src/a.rs"));
    value["seq"] = json!(-1);
    assert_refused(parse(&value), None, Some("seq"));
    assert_refused(Record::parse_line(""), None, None);
    assert_refused(Record::parse_line("[1]"), None, None);
    assert_refused(Record::parse_line("{\"seq\":7"), None, None);
}

#[test]
fn record_parse_closed_refuses_a_blob_reference_outside_the_state_stream() {
    let blob = json!({"blob": digest(), "bytes": 300_000});
    for kind in ["run.status", "segment.open"] {
        assert_refused(parse(&envelope(kind, blob.clone())), Some(7), Some("data"));
    }
}

// CR-1045-2: every kind round-trips byte-identical.

/// One pinned line per kind and one blob reference, each in envelope
/// order with payload fields in declaration order.
const PINNED_LINES: [&str; 6] = [
    concat!(
        r#"{"seq":0,"prev":null,"at":"2027-01-14T09:12:40.118Z","kind":"segment.open","actor":"hub","repo":"ABC","#,
        r#""data":{"stream":"state","segment":"1","prev_segment_head":null,"format":2,"#,
        r#""writer":{"version":"0.1.0-dev.1","instance":"default"}}}"#
    ),
    concat!(
        r#"{"seq":12,"prev":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","#,
        r#""at":"2027-01-14T09:12:41.000Z","kind":"milestone.sealed","actor":"hub","repo":"ABC","#,
        r#""data":{"milestone":"MLS-0012","seal_sha256":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","log_seq":11}}"#
    ),
    EVIDENCE_LINE,
    concat!(
        r#"{"seq":3,"prev":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","#,
        r#""at":"2027-01-14T09:12:42.500Z","kind":"task.status","actor":"OP-0001","repo":"ABC","#,
        r#""data":{"task":"ABC-0141","status":"READY_TO_INTEGRATE"}}"#
    ),
    concat!(
        r#"{"seq":4,"prev":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","#,
        r#""at":"2027-01-31T23:59:59.999Z","kind":"run.status","actor":"hub","repo":"ABC","#,
        r#""data":{"run":"RUN-00000097","status":"INTERRUPTED"}}"#
    ),
    concat!(
        r#"{"seq":5,"prev":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","#,
        r#""at":"2027-01-14T09:12:43.001Z","kind":"criterion.evidence","actor":"hub","repo":"ABC","#,
        r#""data":{"blob":"sha256:9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b9f2c0a1b","bytes":262145}}"#
    ),
];

#[test]
fn record_kinds_roundtrip_pinned_lines() {
    for line in PINNED_LINES {
        let record = Record::parse_line(line).unwrap();
        assert_eq!(record.to_line().unwrap(), line);
    }
    let blob = Record::parse_line(PINNED_LINES[5]).unwrap();
    assert!(matches!(
        blob.payload,
        Payload::Blob { kind: Kind::CriterionEvidence, ref blob } if blob.bytes == 262_145
    ));
}

fn key<T>(pattern: &'static str) -> impl Strategy<Value = T> + Clone
where
    T: std::str::FromStr + std::fmt::Debug,
    T::Err: std::fmt::Debug,
{
    pattern.prop_filter_map("matches the key grammar", |text| text.parse::<T>().ok())
}

fn digest_strategy() -> impl Strategy<Value = Digest> + Clone {
    key("sha256:[0-9a-f]{64}")
}

fn at_strategy() -> impl Strategy<Value = UtcMillis> + Clone {
    "20[0-9]{2}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]\\.[0-9]{3}Z"
        .prop_filter_map("is a UTC millisecond time", |text| {
            UtcMillis::try_from(text).ok()
        })
}

/// An envelope around `payload` with generated `seq`, `prev`, `at`,
/// `actor` and `repo`; `actor` holds any printable text, escapes included.
fn record_with(payload: impl Strategy<Value = Payload>) -> impl Strategy<Value = Record> {
    (
        any::<u64>(),
        prop::option::of(digest_strategy()),
        at_strategy(),
        "\\PC{0,16}",
        key::<ProjectCode>("[A-Z][A-Z0-9_-]{1,15}"),
        payload,
    )
        .prop_map(|(seq, prev, at, actor, repo, payload)| Record {
            seq,
            prev,
            at,
            actor,
            repo,
            payload,
        })
}

fn inline<T: Strategy>(body: T, wrap: fn(T::Value) -> Body) -> impl Strategy<Value = Payload> {
    body.prop_map(move |value| Payload::Inline(wrap(value)))
}

fn segment_open() -> impl Strategy<Value = Payload> {
    let body = (
        select(vec![StreamName::State, StreamName::Run]),
        "[1-9][0-9]{0,3}|20[0-9]{2}-(0[1-9]|1[0-2])",
        prop::option::of(digest_strategy()),
        any::<u32>(),
        key::<Version>("[0-9]{1,2}\\.[0-9]{1,2}\\.[0-9]{1,2}(-dev\\.[1-9])?"),
        "[a-z][a-z0-9-]{0,15}"
            .prop_filter_map("is an instance name", |name| Instance::parse(&name).ok()),
    )
        .prop_map(
            |(stream, segment, prev_segment_head, format, version, instance)| SegmentOpen {
                stream,
                segment,
                prev_segment_head,
                format,
                writer: WriterInfo { version, instance },
            },
        );
    inline(body, Body::SegmentOpen)
}

fn milestone_sealed() -> impl Strategy<Value = Payload> {
    let body = (
        key::<MilestoneKey>("MLS-[0-9]{4}"),
        digest_strategy(),
        any::<u64>(),
    )
        .prop_map(|(milestone, seal_sha256, log_seq)| MilestoneSealed {
            milestone,
            seal_sha256,
            log_seq,
        });
    inline(body, Body::MilestoneSealed)
}

fn criterion_evidence() -> impl Strategy<Value = Payload> {
    let body = (
        key::<TaskKey>("[A-Z][A-Z0-9]{1,6}-[0-9]{4}"),
        key::<CriterionKey>("c[1-9][0-9]{0,2}"),
        "[a-z0-9_.]{1,8}(/[a-z0-9_.]{1,8}){0,3}"
            .prop_filter_map("is a repository-relative path", |text| {
                RelPath::try_from(text).ok()
            }),
        digest_strategy(),
    )
        .prop_map(|(task, criterion, path, sha256)| CriterionEvidence {
            task,
            criterion,
            path,
            sha256,
        });
    inline(body, Body::CriterionEvidence)
}

fn task_status() -> impl Strategy<Value = Payload> {
    let body = (
        key::<TaskKey>("[A-Z]{2,4}-[0-9]{4}"),
        select(TaskStatus::ALL.to_vec()),
    )
        .prop_map(|(task, status)| TaskStatusSet {
            task,
            status,
            request: None,
        });
    inline(body, Body::TaskStatus)
}

fn run_status() -> impl Strategy<Value = Payload> {
    let body = (
        key::<RunKey>("RUN-[0-9]{8}"),
        select(RunStatus::ALL.to_vec()),
    )
        .prop_map(|(run, status)| RunStatusSet::moved(run, status, None));
    inline(body, Body::RunStatus)
}

fn blob_ref() -> impl Strategy<Value = Payload> {
    (
        select(vec![
            Kind::MilestoneSealed,
            Kind::CriterionEvidence,
            Kind::TaskStatus,
        ]),
        digest_strategy(),
        any::<u64>(),
    )
        .prop_map(|(kind, blob, bytes)| Payload::Blob {
            kind,
            blob: BlobRef { blob, bytes },
        })
}

/// Writes `record`, parses the line back and writes it again: the record
/// and the bytes must both come back unchanged.
fn assert_roundtrip(record: &Record) -> Result<(), TestCaseError> {
    let line = record.to_line();
    let parsed = line.as_deref().map(Record::parse_line);
    prop_assert_eq!(parsed.clone(), Ok(Ok(record.clone())), "{:?}", line);
    let again = parsed
        .ok()
        .and_then(Result::ok)
        .map(|parsed| parsed.to_line());
    prop_assert_eq!(again, Some(line));
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn record_kinds_roundtrip_segment_open(record in record_with(segment_open())) {
        assert_roundtrip(&record)?;
    }

    #[test]
    fn record_kinds_roundtrip_milestone_sealed(record in record_with(milestone_sealed())) {
        assert_roundtrip(&record)?;
    }

    #[test]
    fn record_kinds_roundtrip_criterion_evidence(record in record_with(criterion_evidence())) {
        assert_roundtrip(&record)?;
    }

    #[test]
    fn record_kinds_roundtrip_task_status(record in record_with(task_status())) {
        assert_roundtrip(&record)?;
    }

    #[test]
    fn record_kinds_roundtrip_run_status(record in record_with(run_status())) {
        assert_roundtrip(&record)?;
    }

    #[test]
    fn record_kinds_roundtrip_blob_ref(record in record_with(blob_ref())) {
        assert_roundtrip(&record)?;
    }
}

#[test]
fn record_kinds_roundtrip_stream_of_each_kind() {
    assert_eq!(Kind::SegmentOpen.stream(), None);
    assert_eq!(Kind::MilestoneSealed.stream(), Some(StreamName::State));
    assert_eq!(Kind::CriterionEvidence.stream(), Some(StreamName::State));
    assert_eq!(Kind::TaskStatus.stream(), Some(StreamName::State));
    assert_eq!(Kind::RunStatus.stream(), Some(StreamName::Run));
}

// CR-1045-3: the record id.

#[expect(
    clippy::unwrap_used,
    reason = "a fixture line that does not parse fails the test"
)]
fn evidence_record() -> Record {
    Record::parse_line(EVIDENCE_LINE).unwrap()
}

#[test]
fn record_id_canonical_pins_the_fixture_id() {
    let record = evidence_record();
    assert_eq!(record.id().unwrap().as_str(), EVIDENCE_ID);
    let escaped = Record {
        actor: ESCAPED_ACTOR.to_owned(),
        ..record
    };
    assert_eq!(escaped.id().unwrap().as_str(), ESCAPED_ID);
}

#[test]
fn record_id_canonical_ignores_seq_and_prev() {
    let record = evidence_record();
    let moved = Record {
        seq: u64::MAX,
        prev: Some(digest().parse().unwrap()),
        ..record.clone()
    };
    assert_ne!(record.to_line().unwrap(), moved.to_line().unwrap());
    assert_eq!(record.id().unwrap(), moved.id().unwrap());
    // Reading the line back with another key order changes nothing either.
    let reordered = envelope("criterion.evidence", evidence_data("src/a.rs"));
    let mut reordered = reordered;
    reordered["prev"] = Value::Null;
    assert_eq!(
        parse(&reordered).unwrap().id().unwrap().as_str(),
        EVIDENCE_ID
    );
}

#[test]
fn record_id_canonical_changes_with_at_actor_and_one_data_byte() {
    let record = evidence_record();
    let id = record.id().unwrap();
    let changed = [
        Record {
            at: UtcMillis::try_from("2027-01-14T09:12:40.119Z".to_owned()).unwrap(),
            ..record.clone()
        },
        Record {
            actor: "hua".to_owned(),
            ..record.clone()
        },
        Record::parse_line(&EVIDENCE_LINE.replace("src/a.rs", "src/b.rs")).unwrap(),
        Record::parse_line(&EVIDENCE_LINE.replace("\"c1\"", "\"c2\"")).unwrap(),
        Record::parse_line(&EVIDENCE_LINE.replace("\"ABC\"", "\"ABD\"")).unwrap(),
    ];
    for other in changed {
        let other_id = other.id().unwrap();
        assert_ne!(other_id, id, "{}", other.to_line().unwrap());
        assert!(other_id.as_str().starts_with("sha256:"));
        assert_eq!(other_id.as_str().len(), 71);
    }
}

// CR-1045-4: path traversal.

/// Every traversal form, with the [`RepoPath`] rule it breaks, or `None`
/// for the NUL refused by [`RelPath`] itself.
fn traversal_forms() -> Vec<(&'static str, Option<RepoPathRule>)> {
    vec![
        ("../x", Some(RepoPathRule::ParentSegment)),
        ("a/../../x", Some(RepoPathRule::ParentSegment)),
        ("a/..", Some(RepoPathRule::ParentSegment)),
        ("/x", Some(RepoPathRule::Absolute)),
        ("C:\\x", Some(RepoPathRule::DrivePath)),
        ("c:x", Some(RepoPathRule::DrivePath)),
        ("\\\\server\\share\\x", Some(RepoPathRule::Backslash)),
        ("a\\..\\x", Some(RepoPathRule::Backslash)),
        ("", Some(RepoPathRule::Empty)),
        ("src/a\0.rs", None),
        ("\0", None),
    ]
}

#[test]
fn relpath_traversal_refused_by_the_path_type() {
    for (form, rule) in traversal_forms() {
        let refused = match RelPath::try_from(form.to_owned()) {
            Err(RelPathError::Repo(RepoPathError { rule, .. })) => Some(Some(rule)),
            Err(RelPathError::Nul(value)) => {
                assert_eq!(value, form);
                Some(None)
            }
            Ok(_) => None,
        };
        assert_eq!(refused, Some(rule), "{form:?}");
    }
}

#[test]
fn relpath_traversal_refused_in_a_record_naming_the_field() {
    for (form, _) in traversal_forms() {
        let line = envelope("criterion.evidence", evidence_data(form)).to_string();
        assert_refused(Record::parse_line(&line), Some(7), Some("data.path"));
    }
}

#[test]
fn relpath_traversal_refused_accepts_a_plain_relative_path() {
    for path in ["src/a.rs", "a", "a/b/", "a..b/c", ".hidden/x", "x/"] {
        assert_eq!(RelPath::try_from(path.to_owned()).unwrap().as_str(), path);
        parse(&envelope("criterion.evidence", evidence_data(path))).unwrap();
    }
}

#[test]
fn relpath_traversal_refused_for_a_blob_outside_the_digest_form() {
    let bad = [
        format!("sha256:{}", HEX.to_uppercase()),
        format!("sha256:{}", &HEX[2..]),
        format!("md5:{HEX}"),
        "../blobs/x".to_owned(),
        String::new(),
    ];
    for blob in bad {
        let data = json!({"blob": blob, "bytes": 1});
        assert_refused(
            parse(&envelope("criterion.evidence", data)),
            Some(7),
            Some("data.blob"),
        );
    }
    let data = json!({"blob": digest(), "bytes": 1});
    parse(&envelope("criterion.evidence", data)).unwrap();
}

/// The kinds the runtime, the jail and setup write, each with one
/// committed line under `tests/fixtures/run-records/<kind>.jsonl`.
const RUNTIME_KINDS: [Kind; 20] = [
    Kind::RunOpen,
    Kind::RunLaunch,
    Kind::RunPhase,
    Kind::RunStatus,
    Kind::RunSession,
    Kind::RunCheckpoint,
    Kind::RunReport,
    Kind::BatchStep,
    Kind::LoginPaused,
    Kind::Usage,
    Kind::RateLimit,
    Kind::RunStall,
    Kind::BudgetCrossing,
    Kind::RunError,
    Kind::CommitIntent,
    Kind::CommitDone,
    Kind::SandboxDecision,
    Kind::Notice,
    Kind::QuestionSet,
    Kind::JailPcCheck,
];

/// The fixture line of `kind`, without its newline.
#[expect(
    clippy::unwrap_used,
    reason = "a missing fixture or one without its newline fails the test"
)]
fn fixture(kind: Kind) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/run-records")
        .join(format!("{kind}.jsonl"));
    let text = fs::read_to_string(&path).unwrap();
    text.strip_suffix('\n').unwrap().to_owned()
}

#[test]
fn run_record_kinds_parse_their_fixture_and_round_trip_byte_for_byte() {
    for kind in RUNTIME_KINDS {
        let line = fixture(kind);
        let parsed = Record::parse_line(&line);
        assert!(parsed.is_ok(), "{kind}: {parsed:?}");
        let record = parsed.unwrap();
        assert_eq!(record.payload.kind(), kind);
        assert_eq!(record.to_line().unwrap(), line, "{kind}");
        let stream = if matches!(
            kind,
            Kind::QuestionSet | Kind::JailPcCheck | Kind::RunReport
        ) {
            StreamName::State
        } else {
            StreamName::Run
        };
        assert_eq!(kind.stream(), Some(stream), "{kind}");
    }
}

#[test]
fn run_record_kinds_refuse_their_fixture_with_one_extra_field() {
    for kind in RUNTIME_KINDS {
        let mut value: Value = serde_json::from_str(&fixture(kind)).unwrap();
        value["data"]["extra"] = json!(1);
        assert_refused(parse(&value), Some(7), Some("data.extra"));
    }
    for (kind, object, field) in [
        (Kind::RunPhase, "/data/hello", "data.hello.extra"),
        (Kind::QuestionSet, "/data/set", "data.set.extra"),
        (Kind::BatchStep, "/data/ref", "data.ref"),
    ] {
        let mut value: Value = serde_json::from_str(&fixture(kind)).unwrap();
        value
            .pointer_mut(object)
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert("extra".to_owned(), json!(1));
        assert_refused(parse(&value), Some(7), Some(field));
    }
}

#[test]
fn run_record_kinds_refuse_values_outside_their_forms() {
    let short = "4a1f0c3e9b2d7a6c5e8f1b0a3d2c4e6f8a9b0c1";
    let upper = "4A1F0C3E9B2D7A6C5E8F1B0A3D2C4E6F8A9B0C1D";
    let cases = [
        (
            Kind::RunCheckpoint,
            "/data/worktree_head",
            json!(short),
            "data.worktree_head",
        ),
        (
            Kind::RunCheckpoint,
            "/data/worktree_head",
            json!(upper),
            "data.worktree_head",
        ),
        (
            Kind::RunReport,
            "/data/report/verdict",
            json!("done"),
            "data.report.verdict",
        ),
        (Kind::CommitDone, "/data/oid", json!(""), "data.oid"),
        (
            Kind::CommitIntent,
            "/data/worktree",
            json!("../outside"),
            "data.worktree",
        ),
        (Kind::SandboxDecision, "/data/tier", json!(0), "data.tier"),
        (Kind::SandboxDecision, "/data/tier", json!(4), "data.tier"),
        (
            Kind::SandboxDecision,
            "/data/decided_by",
            json!("reviewer:RUN-1"),
            "data.decided_by",
        ),
        (
            Kind::SandboxDecision,
            "/data/decided_by",
            json!("reviewer"),
            "data.decided_by",
        ),
        (
            Kind::SandboxDecision,
            "/data/scope",
            json!("forever"),
            "data.scope",
        ),
        (
            Kind::RunPhase,
            "/data/hello/cache_ttl",
            json!("2h"),
            "data.hello.cache_ttl",
        ),
        (
            Kind::RunStatus,
            "/data/cause",
            json!("drained"),
            "data.cause",
        ),
        (
            Kind::RunStatus,
            "/data/tier0",
            json!({"inside": -1}),
            "data.tier0.inside",
        ),
        (
            Kind::RunStall,
            "/data/started_at",
            json!("2027-01-14T09:10:00Z"),
            "data.started_at",
        ),
        (
            Kind::RateLimit,
            "/data/used_percent",
            json!(256),
            "data.used_percent",
        ),
        (
            Kind::RunOpen,
            "/data/harness",
            json!("claude_code"),
            "data.harness",
        ),
        (
            Kind::RunOpen,
            "/data/activity",
            json!("ship"),
            "data.activity",
        ),
    ];
    for (kind, pointer, bad, field) in cases {
        let mut value: Value = serde_json::from_str(&fixture(kind)).unwrap();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert_refused(parse(&value), Some(7), Some(field));
    }
}

#[test]
fn run_record_kinds_refuse_a_present_null_field_left_out() {
    for (kind, field) in [
        (Kind::RunOpen, "harness"),
        (Kind::RunPhase, "hello"),
        (Kind::BatchStep, "task"),
        (Kind::LoginPaused, "until"),
        (Kind::SandboxDecision, "scope"),
        (Kind::Notice, "subject"),
    ] {
        let mut value: Value = serde_json::from_str(&fixture(kind)).unwrap();
        value["data"].as_object_mut().unwrap().remove(field);
        assert_refused(parse(&value), Some(7), Some(&format!("data.{field}")));
    }
}

#[test]
fn run_record_kinds_refuse_a_batch_step_whose_ref_is_another_steps() {
    let mut value: Value = serde_json::from_str(&fixture(Kind::BatchStep)).unwrap();
    value["data"]["step"] = json!("landed");
    assert_refused(parse(&value), Some(7), Some("data"));
    let sha = "4a1f0c3e9b2d7a6c5e8f1b0a3d2c4e6f8a9b0c1d";
    value["data"]["ref"] = json!({"sha": sha, "source": sha, "onto": sha});
    let record = parse(&value).unwrap();
    assert_eq!(
        Record::parse_line(&record.to_line().unwrap()).unwrap(),
        record
    );
}

/// The `ref` of an `audited` step.
fn audited_ref() -> Value {
    json!({
        "audit_run": "RUN-00000042",
        "verdict": "fail",
        "round": 2,
        "commit": "4a1f0c3e9b2d7a6c5e8f1b0a3d2c4e6f8a9b0c1d",
        "failed": [{"task": "ABC-0141", "gate": "test"}],
    })
}

#[test]
fn run_record_kinds_keep_an_audited_step_with_its_round_commit_and_failed_gates() {
    let mut value: Value = serde_json::from_str(&fixture(Kind::BatchStep)).unwrap();
    value["data"]["task"] = Value::Null;
    value["data"]["step"] = json!("audited");
    value["data"]["ref"] = audited_ref();
    let record = parse(&value).unwrap();
    let line: Value = serde_json::from_str(&record.to_line().unwrap()).unwrap();
    assert_eq!(line, value);
    for field in ["audit_run", "verdict", "round", "commit", "failed"] {
        let mut value = value.clone();
        value["data"]["ref"].as_object_mut().unwrap().remove(field);
        assert!(parse(&value).is_err(), "{field}");
    }
}

/// The `data` of a `finding.recorded` record.
fn finding_data() -> Value {
    json!({
        "scope_ref": "eawf://ABC/batch/BAT-0001",
        "task": "ABC-0141",
        "finding": {
            "id": "R1-01",
            "lens": "audit",
            "criterion_id": "c1",
            "rule_id": null,
            "kind": "unmet_criterion",
            "severity": "blocking",
            "paths": ["src/a.rs"],
            "evidence": "src/a.rs:12",
            "disposition": "open",
            "fix_commit_tree": null,
        },
    })
}

#[test]
fn finding_recorded_round_trips_with_and_without_its_task() {
    let mut without = finding_data();
    without.as_object_mut().unwrap().remove("task");
    for data in [finding_data(), without] {
        let value = envelope("finding.recorded", data);
        let record = parse(&value).unwrap();
        assert_eq!(record.payload.kind(), Kind::FindingRecorded);
        let line: Value = serde_json::from_str(&record.to_line().unwrap()).unwrap();
        assert_eq!(line, value);
    }
    assert_eq!(Kind::FindingRecorded.stream(), Some(StreamName::State));
}

#[test]
fn finding_recorded_refuses_an_unknown_field_and_a_scope_that_is_no_urn() {
    let mut data = finding_data();
    data["round"] = json!(1);
    assert_refused(
        parse(&envelope("finding.recorded", data)),
        Some(7),
        Some("data.round"),
    );
    let mut data = finding_data();
    data["scope_ref"] = json!("BAT-0001");
    assert_refused(
        parse(&envelope("finding.recorded", data)),
        Some(7),
        Some("data.scope_ref"),
    );
}

#[test]
fn run_record_kinds_keep_a_run_status_line_written_before_the_wider_fields() {
    let line = concat!(
        r#"{"seq":7,"prev":null,"at":"2027-01-14T09:12:40.118Z","kind":"run.status","#,
        r#""actor":"hub","repo":"ABC","data":{"run":"RUN-00000042","status":"RUNNING"}}"#
    );
    let record = Record::parse_line(line).unwrap();
    let expected = RunStatusSet::moved("RUN-00000042".parse().unwrap(), RunStatus::Running, None);
    assert_eq!(record.payload, Payload::Inline(Body::RunStatus(expected)));
    assert_eq!(record.to_line().unwrap(), line);
}

#[test]
fn run_record_kinds_drop_unset_run_status_fields_on_write() {
    let mut value: Value = serde_json::from_str(&fixture(Kind::RunStatus)).unwrap();
    let data = value["data"].as_object_mut().unwrap();
    for field in [
        "cause",
        "exit_class",
        "ended_by",
        "worktree_disposition",
        "tier0",
    ] {
        data.insert(field.to_owned(), Value::Null);
    }
    data.insert("salvaged".to_owned(), json!(false));
    let record = parse(&value).unwrap();
    let text = record.to_line().unwrap();
    assert!(
        text.ends_with(r#""data":{"run":"RUN-00000042","status":"COMPLETED"}}"#),
        "{text}"
    );
}

/// The `data` of a `plan.applied` record with every optional field set.
fn plan_applied_data() -> Value {
    json!({
        "plan": "PRV-0002",
        "supersedes": "PRV-0001",
        "milestone": {
            "key": "MLS-0001",
            "track": "TRK-CORE",
            "title": "t",
            "description": "",
            "status": "ACTIVE",
            "branch": "feature/parser",
            "base": "a".repeat(40),
        },
        "batches": [
            {"key": "BAT-0001", "milestone": "MLS-0001", "status": "PLANNED", "title": "Parse"},
        ],
        "tasks": [{
            "key": "ABC-0002",
            "title": "t",
            "kind": "feature",
            "origin": null,
            "intent": "i",
            "criteria": [{"id": "c1", "text": "x", "gate_ids": ["G-01"]}],
            "write_claims": ["src/"],
            "batch": "BAT-0001",
            "gates": [{"id": "G-01", "argv": ["just", "test"]}],
            "status": "PLANNED",
        }],
        "cancelled": ["ABC-0001"],
        "request": {"operation": "op", "idempotency_key": "k", "digest": digest()},
    })
}

#[test]
fn plan_applied_record_round_trips_on_the_state_stream() {
    assert_eq!(Kind::PlanApplied.stream(), Some(StreamName::State));
    let mut bare = plan_applied_data();
    for field in ["supersedes", "request"] {
        bare.as_object_mut().unwrap().remove(field);
    }
    for data in [plan_applied_data(), bare] {
        let record = parse(&envelope("plan.applied", data.clone())).unwrap();
        assert_eq!(record.payload.kind(), Kind::PlanApplied);
        let line = record.to_line().unwrap();
        let written: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(written["data"], data);
        let again = Record::parse_line(&line).unwrap();
        assert_eq!(again, record);
        assert_eq!(again.to_line().unwrap(), line);
    }
}

#[test]
fn plan_applied_record_refuses_an_unknown_or_missing_field() {
    let mut extra = plan_applied_data();
    extra["note"] = json!(1);
    assert_refused(
        parse(&envelope("plan.applied", extra)),
        Some(7),
        Some("data.note"),
    );
    for field in ["plan", "milestone", "batches", "tasks", "cancelled"] {
        let mut data = plan_applied_data();
        data.as_object_mut().unwrap().remove(field);
        let refused = parse(&envelope("plan.applied", data));
        let name = format!("data.{field}");
        assert_refused(refused, Some(7), Some(&name));
    }
}
