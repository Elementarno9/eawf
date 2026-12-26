//! The request and result types of the runtime operations: each parses its
//! closed shape and refuses an unknown field, the dispatch answer carries a
//! Run or a session fall-back with its cause, a control request carries
//! text only with a steer, and every new wire type has its schema file
//! under `schemas/`, equal to its dump and closed.

use std::fs;
use std::path::Path;

use eawf_model::operations::OPERATIONS;
use eawf_model::runtime_ops::{
    AdmissionWait, CeilingReadParams, CostCeilingView, Dispatch, DispatchQueueRead,
    DispatchQueueView, DriverFallback, FallbackDriver, RunControl, RunControlAnswer,
    RunControlKind, RunControlParams, RunStallsAnswer, RunStallsRead, RunUsageReadParams,
    RunUsageView, SessionFallbackCause, TaskDispatchAnswer, TaskDispatchParams, UsageQuality,
};
use eawf_model::schema;
use eawf_model::status::RunStatus;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// The schema names of the runtime operation types, request then result.
const RUNTIME_TYPES: [&str; 12] = [
    "TaskDispatchParams",
    "TaskDispatchAnswer",
    "RunControlParams",
    "RunControlAnswer",
    "DispatchQueueRead",
    "DispatchQueueView",
    "CeilingReadParams",
    "CostCeilingView",
    "RunStallsRead",
    "RunStallsAnswer",
    "RunUsageReadParams",
    "RunUsageView",
];

/// The schema names of the worker protocol types.
const WORKER_TYPES: [&str; 3] = ["AgentReport", "WorkerToHub", "HubToWorker"];

const AT: &str = "2026-12-22T10:00:00Z";

/// Parses `value` as `T`, checks that it serialises back unchanged, and
/// checks that the same value with one more field is refused.
fn closed<T: DeserializeOwned + Serialize>(value: &Value) -> serde_json::Result<T> {
    let parsed: T = serde_json::from_value(value.clone())?;
    assert_eq!(&serde_json::to_value(&parsed)?, value);
    let mut extra = value.clone();
    extra["extra"] = json!(1);
    assert!(serde_json::from_value::<T>(extra).is_err(), "{value}");
    Ok(parsed)
}

fn refused<T: DeserializeOwned>(value: &Value) {
    assert!(
        serde_json::from_value::<T>(value.clone()).is_err(),
        "{value}"
    );
}

fn with(mut value: Value, key: &str, field: Value) -> Value {
    value[key] = field;
    value
}

#[test]
fn task_dispatch_params_carry_cwd_task_and_key() {
    let params = json!({"cwd": "/w", "task": "ABC-0001", "idempotency_key": "k"});
    let parsed: TaskDispatchParams = closed(&params).unwrap();
    assert_eq!(parsed.task.as_str(), "ABC-0001");
    for key in ["cwd", "task", "idempotency_key"] {
        let mut missing = params.clone();
        missing.as_object_mut().unwrap().remove(key);
        refused::<TaskDispatchParams>(&missing);
    }
    for (key, bad) in [
        ("task", json!("ABC-1")),
        ("task", json!("RUN-00000001")),
        ("provider", json!("claude")),
        ("budget", json!(100)),
        ("actor", json!("OP-0001")),
    ] {
        refused::<TaskDispatchParams>(&with(params.clone(), key, bad));
    }
}

#[test]
fn task_dispatch_answer_carries_a_run_or_a_session_fallback_with_its_cause() {
    let launched = json!({
        "task": "ABC-0001", "run": "RUN-00000001", "driver_fallback": null, "replayed": false,
    });
    let parsed: TaskDispatchAnswer = closed(&launched).unwrap();
    assert_eq!(
        parsed.dispatch,
        Dispatch::Run("RUN-00000001".parse().unwrap())
    );

    for (cause, expected) in [
        ("login_unset", SessionFallbackCause::LoginUnset),
        ("login_none", SessionFallbackCause::LoginNone),
        ("unavailable", SessionFallbackCause::Unavailable),
    ] {
        let session = json!({
            "task": "ABC-0001", "run": null, "replayed": true,
            "driver_fallback": {"driver": "session", "cause": cause},
        });
        let parsed: TaskDispatchAnswer = closed(&session).unwrap();
        let fallback = DriverFallback {
            driver: FallbackDriver::Session,
            cause: expected,
        };
        assert_eq!(parsed.dispatch, Dispatch::Session(fallback));
        assert!(parsed.replayed);
    }

    let both = with(
        launched.clone(),
        "driver_fallback",
        json!({"driver": "session", "cause": "login_none"}),
    );
    let neither = with(launched.clone(), "run", Value::Null);
    for conflict in [both, neither] {
        let error = serde_json::from_value::<TaskDispatchAnswer>(conflict).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("exactly one of run and driver_fallback")
        );
    }
    for fallback in [
        json!({"driver": "hub", "cause": "login_none"}),
        json!({"driver": "session", "cause": "rate_limited"}),
        json!({"driver": "session"}),
        json!({"driver": "session", "cause": "login_none", "notice": "x"}),
        json!("session"),
    ] {
        let session = with(
            with(launched.clone(), "run", Value::Null),
            "driver_fallback",
            fallback,
        );
        refused::<TaskDispatchAnswer>(&session);
    }
}

#[test]
fn run_control_params_take_steer_interrupt_or_cancel_with_text_only_on_a_steer() {
    let steer = json!({
        "cwd": "/w", "run": "RUN-00000002", "control": "steer", "text": "use option B",
        "idempotency_key": "k",
    });
    let parsed: RunControlParams = closed(&steer).unwrap();
    assert_eq!(
        parsed.control,
        RunControl::Steer {
            text: Some("use option B".to_owned())
        }
    );
    let nudge: RunControlParams = closed(&with(steer.clone(), "text", Value::Null)).unwrap();
    assert_eq!(nudge.control, RunControl::Steer { text: None });
    assert_eq!(nudge.control.kind(), RunControlKind::Steer);

    for (control, expected) in [
        ("interrupt", RunControl::Interrupt),
        ("cancel", RunControl::Cancel),
    ] {
        let request = with(
            with(steer.clone(), "control", json!(control)),
            "text",
            Value::Null,
        );
        let parsed: RunControlParams = closed(&request).unwrap();
        assert_eq!(parsed.control, expected);
        let error = serde_json::from_value::<RunControlParams>(with(request, "text", json!("x")))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("text comes only with control steer")
        );
    }
    for (key, bad) in [
        ("control", json!("resume")),
        ("control", json!("answer")),
        ("priority", json!("next")),
        ("run", json!("RUN-1")),
    ] {
        refused::<RunControlParams>(&with(steer.clone(), key, bad));
    }

    let answer = json!({
        "run": "RUN-00000002", "control": "cancel", "status": "CANCELLED", "replayed": false,
    });
    let parsed: RunControlAnswer = closed(&answer).unwrap();
    assert_eq!(
        (parsed.control, parsed.status),
        (RunControlKind::Cancel, RunStatus::Cancelled)
    );
}

#[test]
fn queue_read_lists_runs_with_what_each_waits_for_and_the_admission_reading() {
    let read: DispatchQueueRead = closed(&json!({"cwd": "/w"})).unwrap();
    assert_eq!(read.cwd, Path::new("/w"));
    refused::<DispatchQueueRead>(&json!({}));

    let queued = json!({
        "run": "RUN-00000003", "task": "ABC-0002", "status": "QUEUED", "waiting": "memory",
        "estimate_mb": 4096, "queued_at": AT,
    });
    let live = json!({
        "run": "RUN-00000004", "task": null, "status": "RUNNING", "waiting": null,
        "estimate_mb": 768, "queued_at": AT,
    });
    let view = json!({
        "runs": [queued, live],
        "admission": {
            "max_runs": 4, "live_runs": 1, "available_mb": 5000, "reserve_mb": 2048,
            "reviewer_slot_mb": 768,
        },
        "read_at": AT,
    });
    let parsed: DispatchQueueView = closed(&view).unwrap();
    assert_eq!(parsed.runs[0].waiting, Some(AdmissionWait::Memory));
    assert_eq!(parsed.runs[1].task, None);
    assert_eq!(parsed.admission.available_mb, Some(5000));
    let empty: DispatchQueueView = closed(&with(view.clone(), "runs", json!([]))).unwrap();
    assert!(empty.runs.is_empty());

    for waiting in [
        "memory",
        "max_runs",
        "reviewer_slot",
        "login_paused",
        "budget_interlock",
    ] {
        let runs = json!([with(view["runs"][0].clone(), "waiting", json!(waiting))]);
        closed::<DispatchQueueView>(&with(view.clone(), "runs", runs)).unwrap();
    }
    let unknown_wait = json!([with(
        view["runs"][0].clone(),
        "waiting",
        json!("dependency")
    )]);
    refused::<DispatchQueueView>(&with(view.clone(), "runs", unknown_wait));
    let extra_run = json!([with(view["runs"][0].clone(), "legs", json!([]))]);
    refused::<DispatchQueueView>(&with(view.clone(), "runs", extra_run));
    let mut extra_admission = view.clone();
    extra_admission["admission"]["slots"] = json!(2);
    refused::<DispatchQueueView>(&extra_admission);
    refused::<DispatchQueueView>(&with(view, "read_at", json!("yesterday")));
}

#[test]
fn ceiling_read_names_no_repository_and_answers_the_interlock_reading() {
    closed::<CeilingReadParams>(&json!({})).unwrap();
    refused::<CeilingReadParams>(&json!({"cwd": "/w"}));

    let view = json!({
        "ceiling_tokens": 4_000_000, "inflight_tokens": 0, "live_runs": 0, "read_at": AT,
    });
    let parsed: CostCeilingView = closed(&view).unwrap();
    assert_eq!(parsed.ceiling_tokens, 4_000_000);
    refused::<CostCeilingView>(&with(view.clone(), "inflight_tokens", json!(-1)));
    refused::<CostCeilingView>(&with(view, "ceiling_cost_microusd", json!(1)));
}

#[test]
fn stalls_read_lists_each_standing_stall_since_its_last_event() {
    closed::<RunStallsRead>(&json!({"cwd": "/w"})).unwrap();
    let answer = json!({
        "stalls": [{"run": "RUN-00000005", "task": "ABC-0003", "since": AT}],
        "read_at": AT,
    });
    let parsed: RunStallsAnswer = closed(&answer).unwrap();
    assert_eq!(parsed.stalls[0].run.as_str(), "RUN-00000005");
    closed::<RunStallsAnswer>(&json!({"stalls": [], "read_at": AT})).unwrap();
    let extra = json!([{"run": "RUN-00000005", "task": null, "since": AT, "anchor_sequence": 3}]);
    refused::<RunStallsAnswer>(&with(answer, "stalls", extra));
}

#[test]
fn usage_read_sums_tokens_by_kind_against_the_run_cap() {
    let params = json!({"cwd": "/w", "run": "RUN-00000006"});
    closed::<RunUsageReadParams>(&params).unwrap();
    refused::<RunUsageReadParams>(&json!({"cwd": "/w"}));

    let view = json!({
        "run": "RUN-00000006", "input_tokens": 10, "output_tokens": 20,
        "cache_read_tokens": 30, "cache_write_5m_tokens": 40, "cache_write_1h_tokens": 0,
        "cache_write_unclassed_tokens": 0, "reasoning_tokens": 5, "quality": "measured",
        "cap_tokens": 1_000_000,
    });
    let parsed: RunUsageView = closed(&view).unwrap();
    assert_eq!(parsed.quality, Some(UsageQuality::Measured));
    let none: RunUsageView = closed(&with(
        with(view.clone(), "quality", Value::Null),
        "cap_tokens",
        Value::Null,
    ))
    .unwrap();
    assert_eq!((none.quality, none.cap_tokens), (None, None));
    for quality in ["measured", "derived", "estimated", "unavailable"] {
        closed::<RunUsageView>(&with(view.clone(), "quality", json!(quality))).unwrap();
    }
    refused::<RunUsageView>(&with(view.clone(), "quality", json!("guessed")));
    refused::<RunUsageView>(&with(view, "cost_microusd", json!(1)));
}

#[test]
fn each_runtime_operation_names_its_request_and_result_types() {
    let pairs: Vec<(&str, &str)> = RUNTIME_TYPES
        .chunks(2)
        .map(|pair| (pair[0], pair[1]))
        .collect();
    for (request, result) in pairs {
        assert!(
            OPERATIONS
                .iter()
                .any(|op| op.request_type == request && op.result_type == result),
            "no operation takes {request} and answers {result}"
        );
    }
}

#[test]
fn each_new_type_has_a_closed_schema_file_equal_to_its_dump() {
    let schemas = schema::schemas();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
    for name in RUNTIME_TYPES.into_iter().chain(WORKER_TYPES) {
        let dumped = schema::render(&schemas[name]);
        let file = fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        assert_eq!(file, dumped, "schemas/{name}.json differs from its dump");
        let value: Value = serde_json::from_str(&file).unwrap();
        assert_eq!(
            schema::closed_objects(&value),
            Vec::<String>::new(),
            "{name}"
        );
        if value.get("properties").is_some() {
            assert_eq!(value["additionalProperties"], json!(false), "{name}");
        }
    }
}
