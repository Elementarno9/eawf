//! The closed Task kind set and its origin rule, the Run exit classes with
//! their policy, the Run record and the one Finding model.

use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::finding::{
    AuditVerdict, Finding, FindingDisposition, FindingKind, FindingLens, FindingSeverity,
};
use eawf_model::keys::{JobKey, RunKey, TaskKey};
use eawf_model::kind::{DeclaredKind, TaskKind, TaskOrigin};
use eawf_model::run::{
    ExitPolicy, InterruptCause, RunBinding, RunExitClass, RunRecord, WorktreeDisposition,
};
use eawf_model::status::RunStatus;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The Task every kind fixture is written on.
const TASK: &str = "ABC-0001";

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

#[test]
fn task_kind_closed_set_is_exactly_the_five_kinds() {
    let task: TaskKey = TASK.parse().unwrap();
    let wires = ["feature", "fix", "research", "docs", "chore"];
    assert_eq!(TaskKind::ALL.map(TaskKind::as_str), wires);
    for (wire, kind) in wires.into_iter().zip(TaskKind::ALL) {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<TaskKind>(json!(wire)).unwrap(),
            kind
        );
        assert_eq!(TaskKind::parse(&task, wire).unwrap(), kind);
    }
    for wire in ["bugfix", "Feature", "test", ""] {
        assert_refused::<TaskKind>(json!(wire));
    }
}

#[test]
fn task_kind_closed_set_refuses_bugfix_with_the_pinned_message() {
    let task: TaskKey = TASK.parse().unwrap();
    let refusal = TaskKind::parse(&task, "bugfix").unwrap_err();
    assert_eq!(refusal.code, ErrorCode::TaskKindUnknown);
    assert_eq!(refusal.code.exit(), Some(ExitCode::ValidationError));
    assert_eq!(refusal.code.exit().unwrap().code(), 2);
    assert_eq!(
        refusal.message,
        "task_kind_unknown: ABC-0001 kind bugfix; expected feature, fix, research, docs or chore"
    );
    assert_eq!(refusal.entity_ref.as_deref(), Some("ABC-0001"));

    let refusal = DeclaredKind::resolve(&task, Some("bugfix"), None).unwrap_err();
    assert_eq!(refusal.code, ErrorCode::TaskKindUnknown);
}

#[test]
fn task_kind_closed_set_resolves_an_omitted_kind_to_feature() {
    let task: TaskKey = TASK.parse().unwrap();
    assert_eq!(TaskKind::default(), TaskKind::Feature);
    assert_eq!(
        DeclaredKind::resolve(&task, None, None).unwrap(),
        DeclaredKind::Kind(TaskKind::Feature)
    );
    assert_eq!(
        DeclaredKind::resolve(&task, Some("chore"), None).unwrap(),
        DeclaredKind::Kind(TaskKind::Chore)
    );
}

#[test]
fn task_kind_closed_set_admits_legacy_origin_only_without_a_kind() {
    let task: TaskKey = TASK.parse().unwrap();
    assert_eq!(
        serde_json::from_value::<TaskOrigin>(json!("legacy")).unwrap(),
        TaskOrigin::Legacy
    );
    assert_refused::<TaskOrigin>(json!("imported"));
    assert_eq!(
        DeclaredKind::resolve(&task, None, Some(TaskOrigin::Legacy)).unwrap(),
        DeclaredKind::Legacy
    );
    for kind in ["feature", "bugfix"] {
        let refusal =
            DeclaredKind::resolve(&task, Some(kind), Some(TaskOrigin::Legacy)).unwrap_err();
        assert_eq!(refusal.code, ErrorCode::SchemaValidationFailed, "{kind}");
        assert_eq!(refusal.code.exit(), Some(ExitCode::ValidationError));
    }
}

/// Every exit class with its wire name and policy, as spec 06 states them;
/// the match keeps the list exhaustive.
fn exit_classes() -> Vec<(&'static str, RunExitClass, ExitPolicy)> {
    let classes = [
        ("no_report", RunExitClass::NoReport),
        ("crash", RunExitClass::Crash),
        ("oom", RunExitClass::Oom),
        ("turn_cap", RunExitClass::TurnCap),
        ("budget_cap", RunExitClass::BudgetCap),
        ("schema_retry", RunExitClass::SchemaRetry),
        ("rate_limited", RunExitClass::RateLimited),
        ("login_expired", RunExitClass::LoginExpired),
        ("hub_restart", RunExitClass::HubRestart),
        ("protocol_violation", RunExitClass::ProtocolViolation),
        ("auth_mismatch", RunExitClass::AuthMismatch),
        ("cancelled", RunExitClass::Cancelled),
    ];
    classes
        .into_iter()
        .map(|(wire, class)| {
            let policy = match class {
                RunExitClass::TurnCap | RunExitClass::BudgetCap | RunExitClass::SchemaRetry => {
                    ExitPolicy::SalvageTurn
                }
                RunExitClass::Crash
                | RunExitClass::Oom
                | RunExitClass::RateLimited
                | RunExitClass::LoginExpired
                | RunExitClass::HubRestart => ExitPolicy::InfrastructureRetry,
                RunExitClass::ProtocolViolation | RunExitClass::AuthMismatch => {
                    ExitPolicy::FailNoRetry
                }
                RunExitClass::NoReport => ExitPolicy::FailIntoFixLoop,
                RunExitClass::Cancelled => ExitPolicy::EndCancelled,
            };
            (wire, class, policy)
        })
        .collect()
}

#[test]
fn run_exit_class_closed_set_is_exactly_the_twelve() {
    let classes = exit_classes();
    assert_eq!(classes.len(), 12);
    for (wire, class, _) in &classes {
        assert_eq!(serde_json::to_value(class).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<RunExitClass>(json!(wire)).unwrap(),
            *class
        );
    }
    let schema = serde_json::to_string(&schemars::schema_for!(RunExitClass)).unwrap();
    for (wire, _, _) in &classes {
        assert!(schema.contains(&format!("\"{wire}\"")), "{wire}: {schema}");
    }
}

#[test]
fn run_exit_class_closed_set_refuses_interrupted_and_other_values() {
    for wire in ["interrupted", "INTERRUPTED", "timeout", "NoReport", ""] {
        assert_refused::<RunExitClass>(json!(wire));
    }
}

#[test]
fn run_exit_class_closed_set_maps_each_class_to_its_spec_policy() {
    for (wire, class, policy) in exit_classes() {
        assert_eq!(class.policy(), policy, "{wire}");
    }
    let salvage: Vec<_> = exit_classes()
        .into_iter()
        .filter(|(_, class, _)| class.policy() == ExitPolicy::SalvageTurn)
        .map(|(wire, _, _)| wire)
        .collect();
    assert_eq!(salvage, ["turn_cap", "budget_cap", "schema_retry"]);
    assert_eq!(RunExitClass::Cancelled.policy(), ExitPolicy::EndCancelled);
    assert_eq!(RunExitClass::NoReport.policy(), ExitPolicy::FailIntoFixLoop);
}

fn run_record() -> Value {
    json!({
        "key": "RUN-00000001",
        "task_key": "ABC-0001",
        "job_key": null,
        "status": "COMPLETED",
        "exit_class": null,
        "salvaged": false,
        "retry_of": null,
        "interrupted_cause": null,
        "worktree_disposition": null,
    })
}

#[test]
fn run_record_closed_binds_to_a_task_a_job_or_neither() {
    let task: TaskKey = TASK.parse().unwrap();
    let record: RunRecord = serde_json::from_value(run_record()).unwrap();
    assert_eq!(record.binding, RunBinding::Task(task));
    assert_eq!(serde_json::to_value(&record).unwrap(), run_record());

    let job = with(
        with(run_record(), "task_key", json!(null)),
        "job_key",
        json!("JOB-0001"),
    );
    let record: RunRecord = serde_json::from_value(job.clone()).unwrap();
    assert_eq!(
        record.binding,
        RunBinding::Job("JOB-0001".parse::<JobKey>().unwrap())
    );
    assert_eq!(serde_json::to_value(&record).unwrap(), job);

    let helper = without(without(run_record(), "task_key"), "job_key");
    let record: RunRecord = serde_json::from_value(helper).unwrap();
    assert_eq!(record.binding, RunBinding::Helper);
}

#[test]
fn run_record_closed_refuses_both_bindings() {
    assert_refused::<RunRecord>(with(run_record(), "job_key", json!("JOB-0001")));
}

#[test]
fn run_record_closed_exit_class_is_null_for_a_validated_report() {
    let record: RunRecord = serde_json::from_value(run_record()).unwrap();
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!(record.exit_class, None);

    let failed = with(
        with(run_record(), "status", json!("FAILED")),
        "exit_class",
        json!("no_report"),
    );
    let record: RunRecord = serde_json::from_value(failed).unwrap();
    assert_eq!(record.exit_class, Some(RunExitClass::NoReport));
    assert_refused::<RunRecord>(with(run_record(), "exit_class", json!("interrupted")));
}

#[test]
fn run_record_closed_interrupted_cause_admits_only_drain_and_hub_restart() {
    let interrupted = with(run_record(), "status", json!("INTERRUPTED"));
    for (wire, cause) in [
        ("drain", InterruptCause::Drain),
        ("hub_restart", InterruptCause::HubRestart),
    ] {
        let value = with(interrupted.clone(), "interrupted_cause", json!(wire));
        let record: RunRecord = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(record.interrupted_cause, Some(cause));
        assert_eq!(serde_json::to_value(&record).unwrap(), value);
    }
    for wire in ["crash", "upgrade", "Drain", ""] {
        assert_refused::<RunRecord>(with(interrupted.clone(), "interrupted_cause", json!(wire)));
    }
}

#[test]
fn run_record_closed_worktree_disposition_admits_only_keep_reset_saved_and_none() {
    for (wire, disposition) in [
        ("keep", WorktreeDisposition::Keep),
        ("reset_saved", WorktreeDisposition::ResetSaved),
        ("none", WorktreeDisposition::NoWorktree),
    ] {
        let value = with(run_record(), "worktree_disposition", json!(wire));
        let record: RunRecord = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(record.worktree_disposition, Some(disposition));
        assert_eq!(serde_json::to_value(&record).unwrap(), value);
    }
    for wire in ["reset", "discard", "no_worktree", "Keep", ""] {
        assert_refused::<RunRecord>(with(run_record(), "worktree_disposition", json!(wire)));
    }
}

#[test]
fn run_record_closed_salvaged_and_retry_of_round_trip() {
    let value = with(
        with(
            with(run_record(), "exit_class", json!("turn_cap")),
            "salvaged",
            json!(true),
        ),
        "retry_of",
        json!("RUN-00000002"),
    );
    let record: RunRecord = serde_json::from_value(value.clone()).unwrap();
    assert!(record.salvaged);
    assert_eq!(
        record.retry_of,
        Some("RUN-00000002".parse::<RunKey>().unwrap())
    );
    assert_eq!(serde_json::to_value(&record).unwrap(), value);
    assert_refused::<RunRecord>(with(run_record(), "retry_of", json!("RUN-0002")));
}

#[test]
fn run_record_closed_refuses_an_unknown_or_missing_field() {
    assert_refused::<RunRecord>(with(run_record(), "cause", json!("drain")));
    assert_refused::<RunRecord>(without(run_record(), "status"));
    assert_refused::<RunRecord>(with(run_record(), "status", json!("ABANDONED")));
}

fn audit_finding() -> Value {
    json!({
        "id": "R1-01",
        "lens": "audit",
        "criterion_id": "c2",
        "rule_id": null,
        "kind": "unmet_criterion",
        "severity": "blocking",
        "paths": ["crates/eawf-model/src/run.rs"],
        "evidence": "just test -p eawf-model run_record_closed exited 100",
        "disposition": "open",
        "fix_commit_tree": null,
    })
}

fn review_finding() -> Value {
    json!({
        "id": "R2-03",
        "lens": "review",
        "criterion_id": null,
        "rule_id": "eawf.scope",
        "kind": "scope_drift",
        "severity": "major",
        "paths": ["crates/eawf-model/src/finding.rs"],
        "evidence": "crates/eawf-model/src/finding.rs:12",
        "disposition": "fixed",
        "fix_commit_tree": "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    })
}

#[test]
fn finding_one_model_parses_an_audit_and_a_review_finding() {
    let audit: Finding = serde_json::from_value(audit_finding()).unwrap();
    assert_eq!(audit.lens, FindingLens::Audit);
    assert_eq!(audit.kind, FindingKind::UnmetCriterion);
    assert_eq!(audit.criterion_id.as_ref().map(|c| c.as_str()), Some("c2"));
    assert_eq!(serde_json::to_value(&audit).unwrap(), audit_finding());

    let review: Finding = serde_json::from_value(review_finding()).unwrap();
    assert_eq!(review.lens, FindingLens::Review);
    assert_eq!(review.rule_id.as_deref(), Some("eawf.scope"));
    assert_eq!(review.disposition, FindingDisposition::Fixed);
    assert_eq!(serde_json::to_value(&review).unwrap(), review_finding());
}

#[test]
fn finding_one_model_parses_a_review_finding_with_rule_id_omitted() {
    let finding: Finding = serde_json::from_value(without(review_finding(), "rule_id")).unwrap();
    assert_eq!(finding.rule_id, None);
}

#[test]
fn finding_one_model_closed_sets_admit_only_their_values() {
    let closed: [(&str, &[&str], &[&str]); 4] = [
        ("lens", &["audit", "review"], &["jury", "Audit", ""]),
        (
            "kind",
            &[
                "unmet_criterion",
                "defect",
                "quality",
                "scope_drift",
                "design",
            ],
            &["bug", "style", "unmet"],
        ),
        (
            "severity",
            &["blocking", "major", "minor"],
            &["critical", "info", "Major"],
        ),
        (
            "disposition",
            &["open", "fixed", "rebutted", "deferred", "escalated"],
            &["closed", "wontfix", "Open"],
        ),
    ];
    for (field, admitted, refused) in closed {
        for wire in admitted {
            let value = with(audit_finding(), field, json!(wire));
            let finding: Finding = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(&finding).unwrap(), value, "{field}");
        }
        for wire in refused {
            assert_refused::<Finding>(with(audit_finding(), field, json!(wire)));
        }
    }
    assert_eq!(
        serde_json::from_value::<FindingSeverity>(json!("minor")).unwrap(),
        FindingSeverity::Minor
    );
}

#[test]
fn finding_one_model_refuses_an_unknown_field_and_a_malformed_id() {
    assert_refused::<Finding>(with(audit_finding(), "verdict", json!("unmet")));
    assert_refused::<Finding>(with(review_finding(), "round", json!(2)));
    assert_refused::<Finding>(with(audit_finding(), "id", json!("R0-01")));
    assert_refused::<Finding>(with(audit_finding(), "criterion_id", json!("CR-1")));
}

fn audit_verdict() -> Value {
    json!({
        "criteria": [{
            "task": TASK,
            "criterion": "c1",
            "outcome": "not_attempted",
            "evidence": null,
        }],
        "findings": [{
            "task": null,
            "criterion": null,
            "kind": "defect",
            "severity": "major",
            "paths": ["src/lib.rs"],
            "evidence": "src/lib.rs:12",
        }],
    })
}

#[test]
fn audit_verdict_takes_null_or_no_optional_field_and_refuses_an_unknown_one() {
    let full: AuditVerdict = serde_json::from_value(audit_verdict()).unwrap();
    assert_eq!(serde_json::to_value(&full).unwrap(), audit_verdict());
    for (pointer, field) in [
        ("/criteria/0", "evidence"),
        ("/findings/0", "task"),
        ("/findings/0", "criterion"),
    ] {
        let mut value = audit_verdict();
        let object = value.pointer_mut(pointer).unwrap().as_object_mut().unwrap();
        object.remove(field);
        assert_eq!(
            serde_json::from_value::<AuditVerdict>(value).unwrap(),
            full,
            "{pointer}/{field}"
        );
    }
    for pointer in ["", "/criteria/0", "/findings/0"] {
        let mut value = audit_verdict();
        value.pointer_mut(pointer).unwrap()["verdict"] = json!("pass");
        assert_refused::<AuditVerdict>(value);
    }
}

#[test]
fn audit_verdict_refuses_a_missing_part_and_a_value_outside_its_form() {
    for (pointer, field) in [
        ("", "criteria"),
        ("", "findings"),
        ("/criteria/0", "task"),
        ("/criteria/0", "criterion"),
        ("/criteria/0", "outcome"),
        ("/findings/0", "severity"),
        ("/findings/0", "evidence"),
    ] {
        let mut value = audit_verdict();
        let object = value.pointer_mut(pointer).unwrap().as_object_mut().unwrap();
        object.remove(field);
        assert_refused::<AuditVerdict>(value);
    }
    for (pointer, bad) in [
        ("/criteria/0/outcome", json!("pass")),
        ("/criteria/0/task", json!("1")),
        ("/findings/0/severity", json!("info")),
        ("/findings/0/paths/0", json!("../outside")),
    ] {
        let mut value = audit_verdict();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert_refused::<AuditVerdict>(value);
    }
}

#[test]
fn finding_one_model_open_moves_to_any_other_disposition_and_nothing_else_moves() {
    use FindingDisposition::{Deferred, Escalated, Fixed, Open, Rebutted};
    let all = [Open, Fixed, Rebutted, Deferred, Escalated];
    for from in all {
        for to in all {
            assert_eq!(
                from.has_edge(to),
                from == Open && to != Open,
                "{from:?} to {to:?}"
            );
        }
    }
}
