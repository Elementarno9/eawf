//! The PlanRevision submission body, ported from 0.7.4 with the closed
//! Task kind, Task gates and `dry_run` added, and the plan check that
//! reports every plan-time refusal at once.

use eawf_model::error::{DomainError, ErrorCode, ExitCode};
use eawf_model::kind::{DeclaredKind, TaskKind};
use eawf_model::plan::{
    self, COMPLEXITY_CEILING, EffortBucket, GateCoverage, MAX_CRITERIA_PER_TASK, OracleTier,
    PlannedGate, SCOPE_MISMATCH, SubmitPlanParams, TaskUrn, UNGATED_CRITERION, UNRESOLVED_GATE,
};
use serde_json::{Value, json};

/// A 0.7.4 submission trimmed from a stored PlanRevision: two Batches, two
/// Tasks of two criteria each, every criterion naming gate `G-01`.
const FIXTURE: &str = include_str!("fixtures/plan/submit-plan-0.7.4.json");

#[expect(
    clippy::unwrap_used,
    reason = "a fixture that does not parse fails the test"
)]
fn fixture() -> Value {
    let mut value: Value = serde_json::from_str(FIXTURE).unwrap();
    // The 0.7.4 body plus `cwd`, the repository selector.
    value["cwd"] = json!("/repo");
    value
}

#[expect(
    clippy::unwrap_used,
    reason = "a body that does not parse fails the test"
)]
fn parse(value: &Value) -> SubmitPlanParams {
    serde_json::from_value(value.clone()).unwrap()
}

fn check(value: &Value) -> Vec<DomainError> {
    plan::check(&parse(value).proposal)
}

fn gate(id: &str, argv: &[&str]) -> Value {
    json!({"id": id, "argv": argv})
}

/// The fixture with gate `G-01` declared on both Tasks, so it passes the
/// plan check.
fn passing() -> Value {
    let mut value = fixture();
    for index in 0..2 {
        task_at(&mut value, index)["gates"] =
            json!([gate("G-01", &["just", "test", "-p", "eawf-model"])]);
    }
    value
}

fn task_at(value: &mut Value, index: usize) -> &mut Value {
    &mut value["proposal"]["body"]["tasks"][index]
}

/// The fixture with a row in every list the stored plan leaves empty and
/// every added or skipped-when-unset Task field set.
fn every_row() -> Value {
    let mut value = passing();
    let body = &mut value["proposal"]["body"];
    body["citations"] = json!([{
        "finding_ref": "eawf://ABC/campaign-finding/CFN-0001",
        "note": "the finding the plan took its scope from",
    }]);
    body["new_surfaces"] = json!([{
        "surface_id": "rpc.batch.rebind_rewritten",
        "kind": "rpc",
        "producer_ref": "eawf://EAWF/task/EAWF-0769",
    }]);
    body["dropped_tasks"] = json!([{
        "task_ref": "eawf://EAWF/task/EAWF-0768",
        "reason": "folded into the rebind Task",
    }]);
    let task = task_at(&mut value, 1);
    task["kind"] = json!("fix");
    task["exclusive"] = json!(true);
    task["description"] = json!("Rebind recorded commits through a commit map.");
    task["depends_on"] = json!(["eawf://EAWF/task/EAWF-0767"]);
    value
}

/// Calls `visit` with the JSON pointer of every object inside `value`.
fn object_pointers(value: &Value, pointer: &str, visit: &mut impl FnMut(&str)) {
    match value {
        Value::Object(map) => {
            visit(pointer);
            for (key, child) in map {
                object_pointers(child, &format!("{pointer}/{key}"), visit);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                object_pointers(child, &format!("{pointer}/{index}"), visit);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn assert_refused(value: &Value, context: &str) {
    let result = serde_json::from_value::<SubmitPlanParams>(value.clone());
    assert!(
        matches!(&result, Err(error) if error.is_data()),
        "{context}: {result:?}"
    );
}

fn guards(refusals: &[DomainError]) -> Vec<Option<&str>> {
    refusals.iter().map(|r| r.guard.as_deref()).collect()
}

#[test]
fn plan_body_closed_round_trips_the_0_7_4_fixture() {
    let input = fixture();
    let params = parse(&input);
    assert!(!params.dry_run);
    assert_eq!(params.actor, "EAWF-PLANNER");
    assert_eq!(params.proposal.body.tasks.len(), 2);
    assert!(params.proposal.body.tasks.iter().all(|t| t.kind.is_none()));

    let mut output = serde_json::to_value(&params).unwrap();
    assert_eq!(output["dry_run"], json!(false));
    output.as_object_mut().unwrap().remove("dry_run");
    assert_eq!(output, input);
}

#[test]
fn plan_body_closed_round_trips_every_row_kind() {
    let input = every_row();
    let mut output = serde_json::to_value(parse(&input)).unwrap();
    output.as_object_mut().unwrap().remove("dry_run");
    assert_eq!(output, input);
}

#[test]
fn plan_body_closed_has_the_0_7_4_fields_plus_dry_run() {
    let output = serde_json::to_value(parse(&fixture())).unwrap();
    let mut keys: Vec<&str> = output
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["actor", "cwd", "dry_run", "idempotency_key", "proposal"]
    );

    let mut value = fixture();
    value["dry_run"] = json!(true);
    assert!(parse(&value).dry_run);

    for field in ["cwd", "proposal", "actor", "idempotency_key"] {
        let mut value = fixture();
        value.as_object_mut().unwrap().remove(field);
        assert_refused(&value, field);
    }
    let mut value = fixture();
    value["dry_run"] = json!("yes");
    assert_refused(&value, "dry_run as a string");
}

#[test]
fn plan_body_closed_refuses_an_unknown_field_at_every_level() {
    let input = every_row();
    let mut pointers = Vec::new();
    object_pointers(&input, "", &mut |pointer| pointers.push(pointer.to_owned()));
    // Top, proposal, author, body, milestone, appetite, two steps, two
    // Batches, two Tasks with four criteria, their responses and gates,
    // three atoms, one dropped atom, citation, surface, dropped Task.
    assert_eq!(pointers.len(), 29, "{pointers:?}");
    for pointer in &pointers {
        let mut value = input.clone();
        value.pointer_mut(pointer).unwrap()["unknown_field"] = json!(1);
        assert_refused(&value, pointer);
    }
}

#[test]
fn plan_body_closed_admits_every_task_kind_and_refuses_others_at_check() {
    for kind in TaskKind::ALL {
        let mut value = passing();
        task_at(&mut value, 0)["kind"] = json!(kind.as_str());
        let params = parse(&value);
        assert_eq!(
            params.proposal.body.tasks[0].kind.as_deref(),
            Some(kind.as_str())
        );
        assert_eq!(plan::check(&params.proposal), []);
    }
    let mut value = passing();
    task_at(&mut value, 0)["kind"] = json!(7);
    assert_refused(&value, "a kind that is not a string");
}

#[test]
fn plan_body_closed_refuses_values_outside_the_closed_sets() {
    let cases = [
        ("/proposal/author/principal_kind", json!("robot")),
        ("/proposal/body/milestone/appetite", json!("XXL")),
        ("/proposal/body/milestone/appetite/amount", json!(0)),
        ("/proposal/body/tasks/0/priority", json!("P4")),
        ("/proposal/body/tasks/0/role", json!("planner")),
        (
            "/proposal/body/tasks/0/criteria/0/evidence_kind",
            json!("vibes"),
        ),
        ("/proposal/body/tasks/0/criteria/0/oracle_tier", json!(8)),
        (
            "/proposal/body/tasks/0/criteria/0/response/locus",
            json!("pytest-xdist"),
        ),
        (
            "/proposal/body/tasks/0/urn",
            json!("eawf://EAWF/batch/BAT-0405"),
        ),
        ("/proposal/key", json!("PRV-358")),
    ];
    for (pointer, bad) in cases {
        let mut value = fixture();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert_refused(&value, pointer);
    }
}

#[test]
fn plan_body_closed_oracle_tier_is_its_number_on_the_wire() {
    for number in 1..=7_u8 {
        let tier: OracleTier = serde_json::from_value(json!(number)).unwrap();
        assert_eq!(serde_json::to_value(tier).unwrap(), json!(number));
    }
    for number in [0, 8] {
        assert!(serde_json::from_value::<OracleTier>(json!(number)).is_err());
    }
}

#[test]
fn plan_body_closed_task_urn_keeps_its_task_key() {
    let urn: TaskUrn = serde_json::from_value(json!("eawf://EAWF/task/EAWF-0767")).unwrap();
    assert_eq!(urn.key().as_str(), "EAWF-0767");
    assert_eq!(
        serde_json::to_value(&urn).unwrap(),
        json!("eawf://EAWF/task/EAWF-0767")
    );
    let five_slot: TaskUrn =
        serde_json::from_value(json!("eawf://W1/EAWF/R1/task/EAWF-0767")).unwrap();
    assert_eq!(five_slot.key().as_str(), "EAWF-0767");
    for other in [
        "eawf://EAWF/batch/BAT-0405",
        "eawf://EAWF",
        "urn:eawf:job:JOB-0001",
    ] {
        assert!(
            serde_json::from_value::<TaskUrn>(json!(other)).is_err(),
            "{other}"
        );
    }
}

#[test]
fn plan_check_ungated_criterion_refuses_an_empty_gate_list() {
    assert_eq!(check(&passing()), []);

    let mut value = passing();
    task_at(&mut value, 0)["criteria"][0]["gate_ids"] = json!([]);
    let refusals = check(&value);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let refusal = &refusals[0];
    assert_eq!(refusal.code, ErrorCode::SchemaValidationFailed);
    assert_eq!(refusal.code.exit(), Some(ExitCode::ValidationError));
    assert_eq!(refusal.guard.as_deref(), Some(UNGATED_CRITERION));
    assert_eq!(refusal.guard.as_deref(), Some("ungated_criterion"));
    assert_eq!(refusal.entity_ref.as_deref(), Some("EAWF-0767/CR-1018"));

    task_at(&mut value, 0)["criteria"][0]["gate_ids"] = json!(["G-01"]);
    assert_eq!(check(&value), []);
}

#[test]
fn plan_check_ungated_criterion_classifies_an_empty_list_as_ungated() {
    let mut value = passing();
    task_at(&mut value, 0)["criteria"][0]["gate_ids"] = json!([]);
    let params = parse(&value);
    let task = &params.proposal.body.tasks[0];
    assert!(!task.gates.is_empty());
    assert_eq!(
        task.criteria[0].gate_coverage(&task.gates),
        GateCoverage::Ungated
    );
    assert_eq!(task.criteria[0].gate_coverage(&[]), GateCoverage::Ungated);
    assert_eq!(
        task.criteria[1].gate_coverage(&task.gates),
        GateCoverage::Resolved
    );
}

#[test]
fn plan_check_ungated_criterion_spares_an_attested_criterion() {
    let mut value = passing();
    let criterion = &mut task_at(&mut value, 0)["criteria"][0];
    criterion["gate_ids"] = json!([]);
    criterion["evidence_kind"] = json!("attested");
    assert_eq!(check(&value), []);
}

#[test]
fn plan_check_refuses_a_criterion_whose_gate_is_waived() {
    let mut value = passing();
    let criteria = &mut task_at(&mut value, 0)["criteria"];
    criteria[0]["waiver_reason"] = json!("the gate needs a device");
    // Nor does one that binds no gate because a principal attests it.
    criteria[1]["waiver_reason"] = json!("nobody can attest it");
    criteria[1]["gate_ids"] = json!([]);
    criteria[1]["evidence_kind"] = json!("attested");

    let refusals = check(&value);

    let refs: Vec<_> = refusals.iter().map(|one| one.entity_ref.clone()).collect();
    let named = |place: usize| {
        let criterion = &parse(&value).proposal.body.tasks[0].criteria[place];
        Some(format!("EAWF-0767/{}", criterion.id))
    };
    assert_eq!(refs, [named(0), named(1)], "{refusals:?}");
    assert_eq!(guards(&refusals), [Some("waived_criterion"); 2]);
    for refusal in &refusals {
        assert_eq!(refusal.code, ErrorCode::SchemaValidationFailed);
        let named = refusal.entity_ref.as_deref().unwrap_or_default();
        assert!(refusal.message.contains(named), "{}", refusal.message);
        assert!(
            refusal.message.contains("a gate can't be waived"),
            "{}",
            refusal.message
        );
        // A plan that is stored already cannot be edited.
        let remedy = &refusal.remediation;
        assert!(remedy.contains("a new revision"), "{remedy}");
        assert!(remedy.contains("parent_key"), "{remedy}");
    }
}

#[test]
fn plan_check_gate_refs_refuses_an_undeclared_gate_id() {
    let mut value = passing();
    task_at(&mut value, 1)["criteria"][1]["gate_ids"] = json!(["G-01", "G-09"]);
    let refusals = check(&value);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let refusal = &refusals[0];
    assert_eq!(refusal.code, ErrorCode::SchemaValidationFailed);
    assert_eq!(refusal.code.exit().map(ExitCode::code), Some(2));
    assert_eq!(refusal.guard.as_deref(), Some(UNRESOLVED_GATE));
    assert_eq!(refusal.guard.as_deref(), Some("unresolved_gate"));
    assert_eq!(refusal.entity_ref.as_deref(), Some("EAWF-0769/CR-1026"));
    assert!(refusal.message.contains("G-09"), "{}", refusal.message);
    assert!(!refusal.message.contains("G-01"), "{}", refusal.message);
}

#[test]
fn plan_check_gate_refs_resolve_only_inside_their_task() {
    // The stored 0.7.4 plan declares no gate, so every reference is open.
    let refusals = check(&fixture());
    assert_eq!(guards(&refusals), [Some(UNRESOLVED_GATE); 4]);

    let mut value = fixture();
    task_at(&mut value, 0)["gates"] = json!([gate("G-01", &["just", "test"])]);
    let refusals = check(&value);
    let refs: Vec<_> = refusals.iter().map(|r| r.entity_ref.as_deref()).collect();
    assert_eq!(refs, [Some("EAWF-0769/CR-1025"), Some("EAWF-0769/CR-1026")]);
}

#[test]
fn plan_check_gate_refs_resolve_just_and_eawf_heads() {
    let mut value = fixture();
    for index in 0..2 {
        let task = task_at(&mut value, index);
        task["gates"] = json!([
            gate("G-01", &["just", "test", "-p", "eawf-model", "plan_check"]),
            gate("G-02", &["eawf", "plan", "submit", "--check"]),
        ]);
        task["criteria"][1]["gate_ids"] = json!(["G-02"]);
    }
    let params = parse(&value);
    let gates = &params.proposal.body.tasks[0].gates;
    assert_eq!(
        gates.iter().map(|g| g.argv[0].as_str()).collect::<Vec<_>>(),
        ["just", "eawf"]
    );
    let criterion = &params.proposal.body.tasks[0].criteria[1];
    assert_eq!(criterion.gate_coverage(gates), GateCoverage::Resolved);
    assert_eq!(
        criterion.gate_coverage(&[PlannedGate {
            id: "G-01".to_owned(),
            argv: vec!["just".to_owned()],
        }]),
        GateCoverage::Unresolved(vec!["G-02"])
    );
    assert_eq!(plan::check(&params.proposal), []);
}

#[test]
fn plan_check_task_kind_refuses_bugfix_with_the_pinned_message() {
    let mut value = passing();
    task_at(&mut value, 0)["kind"] = json!("bugfix");
    let refusals = check(&value);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let refusal = &refusals[0];
    assert_eq!(refusal.code, ErrorCode::TaskKindUnknown);
    assert_eq!(refusal.code.exit().map(ExitCode::code), Some(2));
    assert_eq!(
        refusal.message,
        "task_kind_unknown: EAWF-0767 kind bugfix; expected feature, fix, research, docs or chore"
    );
    assert_eq!(refusal.entity_ref.as_deref(), Some("EAWF-0767"));
}

#[test]
fn plan_check_task_kind_checks_an_omitted_kind_as_feature() {
    let params = parse(&passing());
    let task = &params.proposal.body.tasks[0];
    assert_eq!(task.kind, None);
    assert_eq!(
        DeclaredKind::resolve(task.urn.key(), task.kind.as_deref(), None).unwrap(),
        DeclaredKind::Kind(TaskKind::Feature)
    );
    assert_eq!(plan::check(&params.proposal), []);
}

#[test]
fn plan_check_task_kind_reports_two_broken_rules_together() {
    let mut value = passing();
    task_at(&mut value, 0)["kind"] = json!("bugfix");
    task_at(&mut value, 1)["criteria"][0]["gate_ids"] = json!([]);
    let refusals = check(&value);
    let codes: Vec<_> = refusals.iter().map(|r| r.code).collect();
    assert_eq!(
        codes,
        [
            ErrorCode::TaskKindUnknown,
            ErrorCode::SchemaValidationFailed
        ]
    );
    assert_eq!(guards(&refusals), [None, Some(UNGATED_CRITERION)]);

    // Inside one Task no rule stops the next either.
    let mut value = passing();
    let task = task_at(&mut value, 0);
    task["kind"] = json!("bugfix");
    task["criteria"][0]["gate_ids"] = json!([]);
    task["criteria"][1]["gate_ids"] = json!(["G-07"]);
    let refusals = check(&value);
    assert_eq!(
        guards(&refusals),
        [None, Some(UNGATED_CRITERION), Some(UNRESOLVED_GATE)]
    );
}

/// The first criterion of the first Task of `value`, copied under a
/// new id, so a Task can carry any number of passing criteria.
fn criterion_copy(value: &Value, id: &str) -> Value {
    let mut criterion = value["proposal"]["body"]["tasks"][0]["criteria"][0].clone();
    criterion["id"] = json!(id);
    criterion
}

#[test]
fn plan_check_complexity_ceiling_admits_eight_criteria_and_refuses_nine() {
    for (count, refused) in [
        (1, false),
        (MAX_CRITERIA_PER_TASK, false),
        (MAX_CRITERIA_PER_TASK + 1, true),
    ] {
        let mut value = passing();
        let criteria: Vec<Value> = (0..count)
            .map(|n| criterion_copy(&value, &format!("CR-{n}")))
            .collect();
        task_at(&mut value, 0)["criteria"] = json!(criteria);
        let refusals = check(&value);
        if refused {
            assert_eq!(guards(&refusals), [Some(COMPLEXITY_CEILING)], "{count}");
            assert_eq!(refusals[0].code, ErrorCode::SchemaValidationFailed);
            assert_eq!(refusals[0].entity_ref.as_deref(), Some("EAWF-0767"));
        } else {
            assert_eq!(refusals, [], "{count}");
        }
    }
}

#[test]
fn plan_check_complexity_ceiling_comes_after_the_kind_and_before_the_criteria() {
    let mut value = passing();
    let mut criteria: Vec<Value> = (0..=MAX_CRITERIA_PER_TASK)
        .map(|n| criterion_copy(&value, &format!("CR-{n}")))
        .collect();
    criteria[0]["gate_ids"] = json!([]);
    let task = task_at(&mut value, 0);
    task["criteria"] = json!(criteria);
    task["kind"] = json!("bugfix");
    assert_eq!(
        guards(&check(&value)),
        [None, Some(COMPLEXITY_CEILING), Some(UNGATED_CRITERION)]
    );
}

#[test]
fn plan_check_scope_mismatch_refuses_a_scope_another_batch_owns() {
    // EAWF-0767 is in BAT-0405; EAWF-0769 is in BAT-0406.
    let cases = [
        ("EAWF-0769 lands first", Some("EAWF-0769")),
        ("after BAT-0406 merges", Some("BAT-0406")),
        ("see eawf://EAWF/task/EAWF-0769.", Some("EAWF-0769")),
        ("EAWF-0767 and BAT-0405 are its own", None),
        ("EAWF-07690 and BAT-0500 are no keys of this plan", None),
    ];
    for (text, foreign) in cases {
        let mut value = passing();
        task_at(&mut value, 0)["criteria"][0]["text"] = json!(text);
        let refusals = check(&value);
        match foreign {
            Some(scope) => {
                assert_eq!(guards(&refusals), [Some(SCOPE_MISMATCH)], "{text}");
                assert_eq!(refusals[0].code, ErrorCode::SchemaValidationFailed);
                assert_eq!(refusals[0].entity_ref.as_deref(), Some("EAWF-0767/CR-1018"));
                assert!(refusals[0].message.contains(scope), "{text}");
            }
            None => assert_eq!(refusals, [], "{text}"),
        }
    }
}

#[test]
fn effort_units_grow_with_the_size_and_a_task_without_one_counts_as_medium() {
    for (bucket, units) in [
        (Some(EffortBucket::Xs), 0.5),
        (Some(EffortBucket::S), 2.0),
        (Some(EffortBucket::M), 6.0),
        (None, 6.0),
        (Some(EffortBucket::L), 16.0),
        (Some(EffortBucket::Xl), 32.0),
    ] {
        let off = (EffortBucket::units(bucket) - units).abs();
        assert!(off < 1e-9, "{bucket:?}");
    }
}

#[test]
fn plan_check_scope_mismatch_reads_the_signal_and_names_each_scope_once() {
    let mut value = passing();
    let criterion = &mut task_at(&mut value, 1)["criteria"][0];
    criterion["text"] = json!("EAWF-0767 and BAT-0405, then EAWF-0767 again");
    criterion["measurable_signal"] = json!("BAT-0405 exits zero");
    let refusals = check(&value);
    assert_eq!(
        guards(&refusals),
        [Some(SCOPE_MISMATCH), Some(SCOPE_MISMATCH)]
    );
    let scopes: Vec<bool> = ["EAWF-0767", "BAT-0405"]
        .iter()
        .zip(&refusals)
        .map(|(scope, refusal)| refusal.message.contains(scope))
        .collect();
    assert_eq!(scopes, [true, true]);
}
