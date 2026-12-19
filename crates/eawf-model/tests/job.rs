//! The `job.start` request shape and its `web` rules, the closed job
//! record, journal steps, statuses and folder roots, and the `job.control`
//! admission rule.

use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::job::{
    JobAction, JobControlAnswer, JobControlParams, JobFolderError, JobKind, JobRecord, JobRef,
    JobStartAnswer, JobStartParams, JobStatus, JobStep, JobStepKind, WebAccess,
};
use eawf_model::keys::JobKey;
use serde_json::{Value, json};

const KINDS: [JobKind; 3] = [JobKind::Research, JobKind::Spike, JobKind::Mockup];
const STATUSES: [JobStatus; 6] = [
    JobStatus::Queued,
    JobStatus::Running,
    JobStatus::Waiting,
    JobStatus::Done,
    JobStatus::Failed,
    JobStatus::Cancelled,
];

fn start_request(skill: &str) -> Value {
    json!({
        "repo": "ABC",
        "skill": skill,
        "args": {"question": "Which parser?"},
        "scope_ref": "eawf://ABC/milestone/MLS-0012",
        "web": "ask",
        "idempotency_key": "k-1",
    })
}

fn parse_start(value: Value) -> Result<JobStartParams, serde_json::Error> {
    serde_json::from_value(value)
}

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

#[test]
fn job_start_request_has_exactly_the_pinned_fields() {
    let params = parse_start(start_request("research")).unwrap();
    assert_eq!(params.repo.as_str(), "ABC");
    assert_eq!(params.skill, JobKind::Research);
    assert_eq!(params.args.get("question"), Some(&json!("Which parser?")));
    assert_eq!(
        params.scope_ref.unwrap().to_string(),
        "eawf://ABC/milestone/MLS-0012"
    );
    assert_eq!(params.web, Some(WebAccess::Ask));
    assert_eq!(params.idempotency_key, "k-1");

    let round_trip = serde_json::to_value(parse_start(start_request("research")).unwrap()).unwrap();
    let mut keys: Vec<&str> = round_trip
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "args",
            "idempotency_key",
            "repo",
            "scope_ref",
            "skill",
            "web"
        ]
    );
}

#[test]
fn job_start_request_refuses_an_unknown_top_level_field() {
    let error = parse_start(with(start_request("research"), "rounds", json!(2))).unwrap_err();
    assert!(error.is_data(), "{error:?}");
}

#[test]
fn job_start_request_refuses_a_missing_required_field() {
    for field in ["repo", "skill", "args", "idempotency_key"] {
        let error = parse_start(without(start_request("research"), field)).unwrap_err();
        assert!(error.is_data(), "{field}: {error:?}");
    }
}

#[test]
fn job_start_request_admits_only_the_three_job_skills() {
    for skill in ["research", "spike", "mockup"] {
        let request = without(start_request(skill), "web");
        assert!(parse_start(request).is_ok(), "{skill}");
    }
    for skill in ["plan", "Research", "", "research "] {
        let error = parse_start(start_request(skill)).unwrap_err();
        assert!(error.is_data(), "{skill:?}: {error:?}");
    }
}

#[test]
fn job_start_request_refuses_args_that_are_not_an_object() {
    for args in [json!([]), json!("question"), json!(null)] {
        let error = parse_start(with(start_request("research"), "args", args)).unwrap_err();
        assert!(error.is_data(), "{error:?}");
    }
}

#[test]
fn job_start_request_admits_an_empty_args_object_and_no_scope() {
    let request = without(
        with(start_request("research"), "args", json!({})),
        "scope_ref",
    );
    let params = parse_start(request).unwrap();
    assert!(params.args.is_empty());
    assert_eq!(params.scope_ref, None);
}

#[test]
fn job_start_request_web_admits_only_docs_ask_open() {
    for (wire, web) in [
        ("docs", WebAccess::Docs),
        ("ask", WebAccess::Ask),
        ("open", WebAccess::Open),
    ] {
        let params = parse_start(with(start_request("research"), "web", json!(wire))).unwrap();
        assert_eq!(params.web, Some(web));
        assert_eq!(params.resolve_web(), Ok(web));
    }
    for wire in ["none", "Docs", ""] {
        let error = parse_start(with(start_request("research"), "web", json!(wire))).unwrap_err();
        assert!(error.is_data(), "{wire:?}: {error:?}");
    }
}

#[test]
fn job_start_request_web_resolves_to_docs_when_absent() {
    for skill in ["research", "spike", "mockup"] {
        let params = parse_start(without(start_request(skill), "web")).unwrap();
        assert_eq!(params.web, None);
        assert_eq!(params.resolve_web(), Ok(WebAccess::Docs), "{skill}");
    }
    let null_web = parse_start(with(start_request("research"), "web", Value::Null)).unwrap();
    assert_eq!(null_web.resolve_web(), Ok(WebAccess::Docs));
}

#[test]
fn job_start_request_refuses_web_for_spike_and_mockup() {
    for skill in ["spike", "mockup"] {
        for web in ["docs", "ask", "open"] {
            let params = parse_start(with(start_request(skill), "web", json!(web))).unwrap();
            let error = params.resolve_web().unwrap_err();
            assert_eq!(error.code, ErrorCode::JobArgsInvalid, "{skill} {web}");
            assert_eq!(error.entity_ref.as_deref(), Some("web"));
            assert_eq!(error.code.exit(), Some(ExitCode::ValidationError));
            assert!(
                error
                    .message
                    .starts_with(&format!("job.start: {skill} refused its arguments: web: ")),
                "{}",
                error.message
            );
        }
    }
}

#[test]
fn job_start_request_refuses_web_inside_args() {
    for skill in ["research", "spike", "mockup"] {
        let request = without(
            with(start_request(skill), "args", json!({"web": "open"})),
            "web",
        );
        let error = parse_start(request).unwrap().resolve_web().unwrap_err();
        assert_eq!(error.code, ErrorCode::JobArgsInvalid, "{skill}");
        assert_eq!(error.entity_ref.as_deref(), Some("args.web"));
    }
    let null_web_arg = with(start_request("research"), "args", json!({"web": null}));
    let error = parse_start(null_web_arg)
        .unwrap()
        .resolve_web()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JobArgsInvalid);
}

fn job_record() -> Value {
    json!({
        "job": "JOB-0007",
        "kind": "research",
        "skill": "research",
        "args": {"question": "Which parser?", "rounds": 2},
        "scope_ref": null,
        "web": "docs",
        "status": "running",
        "budget": {"turns": 400, "tokens": 6_000_000},
        "rounds": [
            {"n": 1, "run": "RUN-00000041", "reviewers": ["RUN-00000042", "RUN-00000043"], "qset": null, "converged": false},
            {"n": 2, "run": "RUN-00000044", "reviewers": [], "qset": "QSET-0003", "converged": true},
        ],
        "verdict": null,
        "stop_reason": null,
    })
}

fn job_step(step: &str) -> Value {
    json!({
        "job": "JOB-0007",
        "round": 1,
        "step": step,
        "run": "RUN-00000041",
        "at": "2026-12-19T10:00:00Z",
    })
}

#[test]
fn job_record_closed_parses_every_field_and_round_trips() {
    let record: JobRecord = serde_json::from_value(job_record()).unwrap();
    assert_eq!(record.job.as_str(), "JOB-0007");
    assert_eq!(record.kind, JobKind::Research);
    assert_eq!(record.status, JobStatus::Running);
    assert_eq!(record.budget.tokens, 6_000_000);
    assert_eq!(record.rounds.len(), 2);
    assert_eq!(
        record.rounds[1].qset.as_ref().unwrap().as_str(),
        "QSET-0003"
    );
    assert_eq!(serde_json::to_value(&record).unwrap(), job_record());
}

#[test]
fn job_record_closed_refuses_an_unknown_field_at_every_level() {
    let mut top = job_record();
    top["round"] = json!(1);
    let mut budget = job_record();
    budget["budget"]["eu"] = json!(12);
    let mut round = job_record();
    round["rounds"][0]["findings_open"] = json!(0);
    for value in [top, budget, round] {
        let error = serde_json::from_value::<JobRecord>(value).unwrap_err();
        assert!(error.is_data(), "{error:?}");
    }
}

#[test]
fn job_record_closed_refuses_a_missing_field() {
    for field in [
        "job", "kind", "skill", "args", "web", "status", "budget", "rounds",
    ] {
        let error = serde_json::from_value::<JobRecord>(without(job_record(), field)).unwrap_err();
        assert!(error.is_data(), "{field}: {error:?}");
    }
}

#[test]
fn job_record_closed_statuses_are_the_six() {
    for (wire, status) in [
        "queued",
        "running",
        "waiting",
        "done",
        "failed",
        "cancelled",
    ]
    .into_iter()
    .zip(STATUSES)
    {
        let record: JobRecord =
            serde_json::from_value(with(job_record(), "status", json!(wire))).unwrap();
        assert_eq!(record.status, status);
        assert_eq!(status.as_str(), wire);
    }
    for wire in ["blocked", "Done", "canceled", ""] {
        let error = serde_json::from_value::<JobRecord>(with(job_record(), "status", json!(wire)))
            .unwrap_err();
        assert!(error.is_data(), "{wire:?}: {error:?}");
    }
}

#[test]
fn job_record_closed_journal_steps_are_the_six() {
    for (wire, step) in [
        ("round_started", JobStepKind::RoundStarted),
        ("drafted", JobStepKind::Drafted),
        ("reviewed", JobStepKind::Reviewed),
        ("asked", JobStepKind::Asked),
        ("reconciled", JobStepKind::Reconciled),
        ("finished", JobStepKind::Finished),
    ] {
        let entry: JobStep = serde_json::from_value(job_step(wire)).unwrap();
        assert_eq!(entry.step, step);
        assert_eq!(serde_json::to_value(&entry).unwrap(), job_step(wire));
    }
    for wire in ["started", "landed", "RoundStarted", ""] {
        let error = serde_json::from_value::<JobStep>(job_step(wire)).unwrap_err();
        assert!(error.is_data(), "{wire:?}: {error:?}");
    }
}

#[test]
fn job_record_closed_journal_step_refuses_an_unknown_field_and_admits_a_null_run() {
    let error =
        serde_json::from_value::<JobStep>(with(job_step("drafted"), "kind", json!("job.step")))
            .unwrap_err();
    assert!(error.is_data(), "{error:?}");
    let entry: JobStep =
        serde_json::from_value(with(job_step("round_started"), "run", Value::Null)).unwrap();
    assert_eq!(entry.run, None);
    let error =
        serde_json::from_value::<JobStep>(with(job_step("drafted"), "run", json!("RUN-0001")))
            .unwrap_err();
    assert!(error.is_data(), "{error:?}");
}

/// The repository-relative folder root of each kind, as the caller that
/// parses an answer supplies it.
fn root_of(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Research | JobKind::Mockup => ".ea/local/research/",
        JobKind::Spike => ".ea/local/spikes/",
    }
}

fn start_answer(kind: &str, folder: &str) -> Value {
    json!({
        "job": "JOB-0007",
        "kind": kind,
        "status": "queued",
        "folder": folder,
        "question": "ACT-0019",
        "replayed": false,
    })
}

#[test]
fn job_record_closed_answer_folder_follows_the_kind_root() {
    for (kind, folder) in [
        ("research", ".ea/local/research/2026-12-19-parser-choice/"),
        ("mockup", ".ea/local/research/2026-12-19-x/"),
        ("spike", ".ea/local/spikes/2026-12-19-parser-spike/"),
    ] {
        let answer: JobStartAnswer = serde_json::from_value(start_answer(kind, folder)).unwrap();
        assert_eq!(answer.folder, folder);
        assert_eq!(answer.check_folder(root_of(answer.kind)), Ok(()));
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            start_answer(kind, folder)
        );
    }
}

#[test]
fn job_record_closed_answer_refuses_any_other_folder_root() {
    for (kind, folder) in [
        ("research", ".ea/local/spikes/2026-12-19-parser/"),
        ("mockup", ".ea/local/mockups/2026-12-19-parser/"),
        ("mockup", ".ea/local/spikes/2026-12-19-parser/"),
        ("spike", ".ea/local/research/2026-12-19-parser/"),
        ("research", "x/.ea/local/research/2026-12-19-parser/"),
        ("research", ".ea/local/reports/2026-12-19-parser/"),
        ("research", ".ea/local/research/2026-12-19-parser"),
        ("research", ".ea/local/research/2026-12-19-/"),
        ("research", ".ea/local/research/2026-12-1-parser/"),
        ("research", ".ea/local/research/2026-12-19-a/b/"),
        ("research", ".ea/local/research/"),
        ("research", ""),
    ] {
        let answer: JobStartAnswer = serde_json::from_value(start_answer(kind, folder)).unwrap();
        let root = root_of(answer.kind);
        assert_eq!(
            answer.check_folder(root),
            Err(JobFolderError {
                kind: answer.kind,
                root: root.to_owned(),
                folder: folder.to_owned(),
            }),
            "{kind} {folder:?} was admitted"
        );
    }
}

#[test]
fn job_record_closed_answer_folder_refusal_names_the_supplied_root() {
    let answer: JobStartAnswer = serde_json::from_value(start_answer(
        "spike",
        ".ea/local/research/2026-12-19-parser/",
    ))
    .unwrap();
    let error = answer.check_folder(root_of(JobKind::Spike)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "\".ea/local/research/2026-12-19-parser/\" is not a spike job folder: \
         expected .ea/local/spikes/<DATE>-<SLUG>/"
    );
}

#[test]
fn job_record_closed_answer_refuses_an_unknown_field() {
    let value = with(
        start_answer("research", ".ea/local/research/2026-12-19-parser/"),
        "round",
        json!(1),
    );
    assert!(serde_json::from_value::<JobStartAnswer>(value).is_err());
}

#[test]
fn job_record_closed_control_answer_and_job_ref_are_closed() {
    let answer: JobControlAnswer = serde_json::from_value(
        json!({"job": "JOB-0007", "status": "running", "round": 3, "replayed": true}),
    )
    .unwrap();
    assert_eq!(answer.round, 3);
    let extra = json!({"job": "JOB-0007", "status": "running", "round": 3, "replayed": true, "kind": "research"});
    assert!(serde_json::from_value::<JobControlAnswer>(extra).is_err());

    let skill: JobRef =
        serde_json::from_value(json!({"job": "JOB-0007", "kind": "spike"})).unwrap();
    assert!(matches!(skill, JobRef::Skill(ref r) if r.kind == JobKind::Spike));
    let effect: JobRef = serde_json::from_value(json!({"effect_job": "memory-review"})).unwrap();
    assert!(matches!(effect, JobRef::Effect(ref r) if r.effect_job == "memory-review"));
    let mixed = json!({"job": "JOB-0007", "kind": "spike", "effect_job": "x"});
    assert!(serde_json::from_value::<JobRef>(mixed).is_err());
}

fn control(job: &JobKey, action: JobAction) -> JobControlParams {
    JobControlParams {
        job: job.clone(),
        action,
        idempotency_key: "k-2".to_owned(),
    }
}

/// The outcome spec 23 gives every action, kind and status.
fn admitted(action: JobAction, kind: JobKind, status: JobStatus) -> bool {
    use JobStatus::{Cancelled, Done, Failed};
    match action {
        JobAction::Deepen => kind == JobKind::Research && !matches!(status, Cancelled | Failed),
        JobAction::Cancel => !matches!(status, Done | Failed | Cancelled),
        JobAction::Retry => status == Failed,
    }
}

#[test]
fn job_control_rules_give_the_spec_outcome_for_every_pair() {
    let job: JobKey = "JOB-0007".parse().unwrap();
    for action in [JobAction::Deepen, JobAction::Cancel, JobAction::Retry] {
        for kind in KINDS {
            for status in STATUSES {
                let outcome = control(&job, action).admit(kind, status);
                if admitted(action, kind, status) {
                    assert_eq!(outcome, Ok(()), "{action:?} {kind:?} {status:?}");
                } else {
                    let error = outcome.unwrap_err();
                    assert_eq!(error.code, ErrorCode::JobActionRefused);
                    assert_eq!(error.code.exit(), Some(ExitCode::StateConflict));
                    assert_eq!(error.entity_ref.as_deref(), Some("JOB-0007"));
                }
            }
        }
    }
}

#[test]
fn job_control_rules_pin_the_named_cases() {
    let job: JobKey = "JOB-0007".parse().unwrap();
    use JobAction::{Cancel, Deepen, Retry};
    use JobKind::{Mockup, Research, Spike};
    use JobStatus::{Cancelled, Done, Failed, Queued, Running, Waiting};
    let cases = [
        (Deepen, Spike, Running, false),
        (Deepen, Mockup, Done, false),
        (Deepen, Research, Cancelled, false),
        (Deepen, Research, Failed, false),
        (Cancel, Research, Done, false),
        (Cancel, Spike, Failed, false),
        (Cancel, Mockup, Cancelled, false),
        (Retry, Research, Done, false),
        (Retry, Spike, Queued, false),
        (Deepen, Research, Running, true),
        (Deepen, Research, Done, true),
        (Cancel, Spike, Queued, true),
        (Cancel, Research, Running, true),
        (Cancel, Mockup, Waiting, true),
        (Retry, Spike, Failed, true),
    ];
    for (action, kind, status, admits) in cases {
        let outcome = control(&job, action).admit(kind, status);
        assert_eq!(outcome.is_ok(), admits, "{action:?} {kind:?} {status:?}");
    }
}

#[test]
fn job_control_rules_request_requires_the_idempotency_key() {
    let job: JobKey = "JOB-0007".parse().unwrap();
    let params: JobControlParams = serde_json::from_value(
        json!({"job": "JOB-0007", "action": "deepen", "idempotency_key": "k-2"}),
    )
    .unwrap();
    assert_eq!(params, control(&job, JobAction::Deepen));
    for value in [
        json!({"job": "JOB-0007", "action": "deepen"}),
        json!({"job": "JOB-0007", "action": "pause", "idempotency_key": "k"}),
        json!({"job": "JOB-0007", "action": "retry", "idempotency_key": "k", "round": 2}),
        json!({"job": "JOB-07", "action": "retry", "idempotency_key": "k"}),
    ] {
        let error = serde_json::from_value::<JobControlParams>(value).unwrap_err();
        assert!(error.is_data(), "{error:?}");
    }
}
