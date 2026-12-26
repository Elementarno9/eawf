//! The worker protocol: the closed message kinds of each direction, the
//! fields of `hello`, `steer` and `guard.judge` and its answers, the
//! `AgentReport`, and the `protocol_violation` refusal of any line the
//! closed model does not admit.

use std::collections::BTreeSet;

use eawf_model::run::RunExitClass;
use eawf_model::seal::Outcome;
use eawf_model::worker::{
    AgentReport, ArtifactKind, AuthSource, CacheTtl, Denied, GuardJudge, Hello, HubAnswer,
    HubControl, HubToWorker, Judgement, Refusal, RefusalTier, Reply, SteerPriority, Verdict,
    WorkerToHub,
};
use schemars::JsonSchema;
use serde_json::{Value, json};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// The `const` of `property` in each subschema of the root's `oneOf`, or
/// `None` when a subschema has none.
fn tag_consts<T: JsonSchema>(property: &str) -> Option<BTreeSet<String>> {
    let schema = schemars::schema_for!(T);
    let mut root = schema.as_value();
    // The hub's control kinds sit one level down, under the untagged
    // union with the answer.
    if let Some(any) = root.get("anyOf").and_then(Value::as_array) {
        let control = any.first()?["$ref"].as_str()?.rsplit('/').next()?;
        root = &schema.as_value()["$defs"][control];
    }
    root["oneOf"]
        .as_array()?
        .iter()
        .map(|variant| {
            Some(
                variant["properties"][property]["const"]
                    .as_str()?
                    .to_owned(),
            )
        })
        .collect()
}

fn hello() -> Value {
    json!({
        "kind": "hello", "protocol": "1.0", "effort_applied": "high",
        "model_applied": "claude-opus-5-5", "sdk_version": "0.3.355",
        "cli_version": "2.1.355", "auth_source": "subscription", "cache_ttl": "5m",
    })
}

fn guard_judge() -> Value {
    json!({
        "kind": "guard.judge", "id": 7, "run": "RUN-00000001", "tool": "Bash",
        "class": "git.ref_write", "target_class": "git_local", "input_digest": DIGEST,
    })
}

fn report() -> Value {
    json!({
        "verdict": "pass-with-followups",
        "criteria": [
            {"id": "c1", "outcome": "met", "evidence_refs": ["just test -p eawf-model exit 0"]},
            {"id": "c2", "outcome": "not_attempted", "evidence_refs": []},
        ],
        "changed_paths": ["crates/eawf-model/src/worker.rs"],
        "artifacts": [{"path": "brief.md", "kind": "brief", "sha256": "ab".repeat(32)}],
        "followups": ["wire the supervisor"],
        "summary": "Added the protocol.",
        "question_set": null,
    })
}

fn question_set() -> Value {
    json!({
        "key": "QSET-0001",
        "revision": 1,
        "title": "Which login",
        "scope_ref": "eawf://ABC/milestone/MLS-0001",
        "asked_by": {"principal": "agent", "run": "RUN-00000001"},
        "questions": ["ACT-0001"],
        "bulk": {"all_recommended": true},
    })
}

/// One valid line of each worker-to-hub kind.
fn worker_lines() -> Vec<Value> {
    vec![
        hello(),
        json!({"kind": "event", "payload": {"type": "assistant", "message": {}}}),
        guard_judge(),
        json!({"kind": "tool.call", "id": 8, "operation": "question.read", "params": {}}),
        json!({"kind": "report", "report": report()}),
    ]
}

fn parse(line: &Value) -> Result<WorkerToHub, RunExitClass> {
    WorkerToHub::parse(&line.to_string()).map_err(|violation| violation.exit_class())
}

fn with(mut value: Value, key: &str, field: Value) -> Value {
    value[key] = field;
    value
}

#[test]
fn worker_kinds_are_exactly_hello_event_guard_judge_tool_call_and_report() {
    let kinds: BTreeSet<String> = ["hello", "event", "guard.judge", "tool.call", "report"]
        .map(str::to_owned)
        .into();
    assert_eq!(tag_consts::<WorkerToHub>("kind"), Some(kinds));
    for line in worker_lines() {
        let message = parse(&line).unwrap();
        assert_eq!(serde_json::to_value(&message).unwrap(), line);
    }
}

#[test]
fn hub_kinds_are_exactly_steer_interrupt_and_cancel() {
    let kinds: BTreeSet<String> = ["steer", "interrupt", "cancel"].map(str::to_owned).into();
    assert_eq!(tag_consts::<HubToWorker>("kind"), Some(kinds));
    let lines = [
        (
            json!({"kind": "steer", "priority": "next", "text": "continue"}),
            HubControl::Steer {
                priority: SteerPriority::Next,
                text: "continue".to_owned(),
            },
        ),
        (json!({"kind": "interrupt"}), HubControl::Interrupt {}),
        (json!({"kind": "cancel"}), HubControl::Cancel {}),
    ];
    for (line, control) in lines {
        let parsed: HubToWorker = serde_json::from_value(line.clone()).unwrap();
        assert_eq!(parsed, HubToWorker::Control(control));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), line);
    }
}

#[test]
fn an_unknown_worker_kind_or_field_is_a_protocol_violation() {
    let mut refused = vec![
        json!({"kind": "pause"}),
        json!({"kind": "Hello"}),
        json!({"protocol": "1.0"}),
        json!({"kind": "steer", "priority": "now", "text": "x"}),
        json!([]),
        json!(null),
        with(hello(), "cache_ttl", json!("10m")),
        with(hello(), "auth_source", json!("oauth")),
        with(guard_judge(), "input_digest", json!("sha256:00")),
        json!({"kind": "report", "report": with(report(), "verdict", json!("partial"))}),
        json!({"kind": "report", "report": with(report(), "notes", json!("x"))}),
        json!({"kind": "report", "report": with(report(), "changed_paths", json!(["/etc/passwd"]))}),
        json!({"kind": "tool.call", "id": 8, "operation": "question.read", "params": []}),
    ];
    // One unknown field and one missing field on each kind.
    for line in worker_lines() {
        refused.push(with(line.clone(), "extra", json!(1)));
        let mut missing = line;
        let field = missing
            .as_object()
            .unwrap()
            .keys()
            .find(|key| *key != "kind")
            .unwrap()
            .clone();
        missing.as_object_mut().unwrap().remove(&field);
        refused.push(missing);
    }
    for line in refused {
        assert_eq!(
            parse(&line).unwrap_err(),
            RunExitClass::ProtocolViolation,
            "{line}"
        );
    }
    for text in ["", " ", "not json", "{\"kind\": \"hello\"", "{}"] {
        let violation = WorkerToHub::parse(text).unwrap_err();
        assert_eq!(violation.exit_class(), RunExitClass::ProtocolViolation);
        assert!(violation.to_string().starts_with("protocol_violation: "));
    }
}

#[test]
fn an_unknown_hub_kind_or_field_is_refused() {
    for line in [
        json!({"kind": "pause"}),
        json!({"kind": "steer", "priority": "later", "text": "x"}),
        json!({"kind": "steer", "priority": "next"}),
        json!({"kind": "steer", "priority": "next", "text": "x", "extra": 1}),
        json!({"kind": "interrupt", "extra": 1}),
        json!({"kind": "cancel", "reason": "x"}),
        json!({"answer": 7, "reply": {"result": {}}, "extra": 1}),
        json!({"answer": 7, "reply": {"result": {}, "refusal": {}}}),
        json!({"answer": 7, "reply": {"verdict": {}}}),
        json!({"answer": 7, "reply": {"judgement": {"decision": "allow"}}}),
        json!({"answer": 7, "reply": {"judgement": {"decision": "ask", "rule_id": "r"}}}),
        json!({"answer": 7, "reply": {"judgement": {"decision": "allow", "rule_id": "r", "x": 1}}}),
        json!({}),
    ] {
        assert!(
            serde_json::from_value::<HubToWorker>(line.clone()).is_err(),
            "{line}"
        );
    }
}

#[test]
fn hello_holds_its_seven_fields_and_cache_ttl_is_5m_or_1h() {
    let sdk = Hello {
        protocol: "1.0".to_owned(),
        effort_applied: "high".to_owned(),
        model_applied: "claude-opus-5-5".to_owned(),
        sdk_version: Some("0.3.355".to_owned()),
        cli_version: "2.1.355".to_owned(),
        auth_source: AuthSource::Subscription,
        cache_ttl: CacheTtl::FiveMinutes,
    };
    assert_eq!(parse(&hello()), Ok(WorkerToHub::Hello(sdk.clone())));

    let cli = with(
        with(hello(), "sdk_version", Value::Null),
        "cache_ttl",
        json!("1h"),
    );
    let cli_hello = Hello {
        sdk_version: None,
        cache_ttl: CacheTtl::OneHour,
        auth_source: AuthSource::ApiKey,
        ..sdk.clone()
    };
    assert_eq!(
        parse(&with(cli, "auth_source", json!("api_key"))),
        Ok(WorkerToHub::Hello(cli_hello))
    );
    let third = Hello {
        auth_source: AuthSource::ThirdParty,
        ..sdk
    };
    assert_eq!(
        parse(&with(hello(), "auth_source", json!("third_party"))),
        Ok(WorkerToHub::Hello(third))
    );
}

#[test]
fn steer_holds_priority_next_or_now_and_text() {
    let now: HubToWorker =
        serde_json::from_value(json!({"kind": "steer", "priority": "now", "text": "use B"}))
            .unwrap();
    assert_eq!(
        now,
        HubToWorker::Control(HubControl::Steer {
            priority: SteerPriority::Now,
            text: "use B".to_owned(),
        })
    );
    let empty: HubToWorker =
        serde_json::from_value(json!({"kind": "steer", "priority": "next", "text": ""})).unwrap();
    assert!(
        matches!(empty, HubToWorker::Control(HubControl::Steer { text, .. }) if text.is_empty())
    );
}

#[test]
fn guard_judge_holds_its_fields_and_is_answered_allow_deny_or_review_with_a_rule() {
    let judge = GuardJudge {
        id: 7,
        run: "RUN-00000001".parse().unwrap(),
        tool: "Bash".to_owned(),
        class: "git.ref_write".to_owned(),
        target_class: "git_local".to_owned(),
        input_digest: DIGEST.parse().unwrap(),
    };
    assert_eq!(parse(&guard_judge()), Ok(WorkerToHub::GuardJudge(judge)));

    let decisions: BTreeSet<String> = ["allow", "deny", "review"].map(str::to_owned).into();
    assert_eq!(tag_consts::<Judgement>("decision"), Some(decisions));

    let refusal = json!({
        "denied": true, "rule_id": "git.ref_write", "tier": 1,
        "reason": "a worker writes no git ref", "remedy": "the hub records your changes; list them in your report",
    });
    let deny = Refusal {
        denied: Denied,
        rule_id: "git.ref_write".to_owned(),
        tier: RefusalTier::Rule,
        reason: "a worker writes no git ref".to_owned(),
        remedy: "the hub records your changes; list them in your report".to_owned(),
    };
    let answers = [
        (
            json!({"decision": "allow", "rule_id": "egress.docs"}),
            Judgement::Allow {
                rule_id: "egress.docs".to_owned(),
            },
        ),
        (
            json!({"decision": "review", "rule_id": "write.unclaimed_config"}),
            Judgement::Review {
                rule_id: "write.unclaimed_config".to_owned(),
            },
        ),
        (
            json!({"decision": "deny", "refusal": refusal}),
            Judgement::Deny { refusal: deny },
        ),
    ];
    for (judgement, expected) in answers {
        let line = json!({"answer": 7, "reply": {"judgement": judgement}});
        let parsed: HubToWorker = serde_json::from_value(line.clone()).unwrap();
        let answer = HubAnswer {
            answer: 7,
            reply: Reply::Judgement(expected),
        };
        assert_eq!(parsed, HubToWorker::Answer(answer));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), line);
    }

    // The refusal holds its five keys and nothing else; denied is true and
    // the tier is 1 to 3.
    let tool_refusal = json!({"answer": 8, "reply": {"refusal": refusal}});
    assert!(serde_json::from_value::<HubToWorker>(tool_refusal).is_ok());
    for (key, bad) in [
        ("denied", json!(false)),
        ("tier", json!(0)),
        ("tier", json!(4)),
        ("extra", json!("x")),
    ] {
        let line = json!({"answer": 8, "reply": {"refusal": with(refusal.clone(), key, bad)}});
        assert!(
            serde_json::from_value::<HubToWorker>(line.clone()).is_err(),
            "{line}"
        );
    }
    let result = json!({"answer": 8, "reply": {"result": {"status": "ok"}}});
    let parsed: HubToWorker = serde_json::from_value(result).unwrap();
    assert!(matches!(
        parsed,
        HubToWorker::Answer(HubAnswer {
            answer: 8,
            reply: Reply::Result(_)
        })
    ));
}

#[test]
fn agent_report_holds_its_fields_with_closed_verdicts_outcomes_and_artifact_kinds() {
    let parsed: AgentReport = serde_json::from_value(report()).unwrap();
    assert_eq!(parsed.verdict, Verdict::PassWithFollowups);
    assert_eq!(parsed.criteria.len(), 2);
    assert_eq!(parsed.criteria[0].id.as_str(), "c1");
    assert_eq!(parsed.criteria[0].outcome, Outcome::Met);
    assert_eq!(parsed.criteria[1].outcome, Outcome::NotAttempted);
    assert!(parsed.criteria[1].evidence_refs.is_empty());
    assert_eq!(
        parsed.changed_paths[0].as_str(),
        "crates/eawf-model/src/worker.rs"
    );
    assert_eq!(parsed.artifacts[0].kind, ArtifactKind::Brief);
    assert_eq!(parsed.artifacts[0].path.as_str(), "brief.md");
    assert_eq!(parsed.followups, ["wire the supervisor"]);
    assert_eq!(parsed.summary, "Added the protocol.");
    assert_eq!(parsed.question_set, None);
    assert_eq!(serde_json::to_value(&parsed).unwrap(), report());

    for (verdict, expected) in [
        ("pass", Verdict::Pass),
        ("pass-with-followups", Verdict::PassWithFollowups),
        ("fail", Verdict::Fail),
        ("blocked", Verdict::Blocked),
    ] {
        let parsed: AgentReport =
            serde_json::from_value(with(report(), "verdict", json!(verdict))).unwrap();
        assert_eq!(parsed.verdict, expected);
    }
    for outcome in ["met", "unmet", "not_attempted"] {
        let criteria = json!([{"id": "c1", "outcome": outcome, "evidence_refs": []}]);
        assert!(
            serde_json::from_value::<AgentReport>(with(report(), "criteria", criteria)).is_ok()
        );
    }
    for kind in [
        "brief", "round", "review", "sources", "spike", "mockup", "report",
    ] {
        let artifacts = json!([{"path": "out.md", "kind": kind, "sha256": "00".repeat(32)}]);
        assert!(
            serde_json::from_value::<AgentReport>(with(report(), "artifacts", artifacts)).is_ok()
        );
    }

    // An empty Run: no criteria, paths, artifacts or followups.
    let empty = json!({
        "verdict": "fail", "criteria": [], "changed_paths": [], "artifacts": [],
        "followups": [], "summary": "",
    });
    let parsed: AgentReport = serde_json::from_value(empty).unwrap();
    assert!(parsed.criteria.is_empty() && parsed.question_set.is_none());

    for (key, bad) in [
        ("verdict", json!("PASS")),
        ("verdict", json!("pass_with_followups")),
        (
            "criteria",
            json!([{"id": "CR-1", "outcome": "met", "evidence_refs": []}]),
        ),
        (
            "criteria",
            json!([{"id": "c1", "outcome": "partly", "evidence_refs": []}]),
        ),
        ("criteria", json!([{"id": "c1", "outcome": "met"}])),
        (
            "artifacts",
            json!([{"path": "../x", "kind": "brief", "sha256": ""}]),
        ),
        (
            "artifacts",
            json!([{"path": "x", "kind": "log", "sha256": ""}]),
        ),
        (
            "artifacts",
            json!([{"path": "x", "kind": "brief", "sha256": "", "bytes": 1}]),
        ),
        ("summary", Value::Null),
    ] {
        let value = with(report(), key, bad);
        assert!(
            serde_json::from_value::<AgentReport>(value.clone()).is_err(),
            "{value}"
        );
    }
}

#[test]
fn question_set_is_accepted_only_with_verdict_blocked() {
    let blocked = with(
        with(report(), "verdict", json!("blocked")),
        "question_set",
        question_set(),
    );
    let parsed: AgentReport = serde_json::from_value(blocked.clone()).unwrap();
    assert_eq!(
        parsed.question_set.as_ref().unwrap().key.as_str(),
        "QSET-0001"
    );
    assert_eq!(serde_json::to_value(&parsed).unwrap(), blocked);

    let blocked_without: AgentReport =
        serde_json::from_value(with(report(), "verdict", json!("blocked"))).unwrap();
    assert_eq!(blocked_without.question_set, None);

    for verdict in ["pass", "pass-with-followups", "fail"] {
        let value = with(
            with(report(), "verdict", json!(verdict)),
            "question_set",
            question_set(),
        );
        let error = serde_json::from_value::<AgentReport>(value.clone()).unwrap_err();
        assert!(error.to_string().contains("question_set"), "{error}");
        let line = json!({"kind": "report", "report": value});
        assert_eq!(parse(&line).unwrap_err(), RunExitClass::ProtocolViolation);
    }
}
