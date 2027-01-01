//! What `eawf run show` adds from the repository's log to the hub's facts:
//! tokens, budget crossings, stalls, the last error, the gates and the
//! jail's decisions. Each test writes the records of a Run through the store's log
//! writer and runs the built binary against a stand-in hub.
#![cfg(unix)]

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Instance, Repo};
use eawf_model::projection::{ProjectionRow, RouteProjection, TruthField};
use eawf_model::status::RunStatus;
use eawf_store::log::{Clock, Log, NewRecord};
use eawf_store::record::{
    Activity, BatchStep, BatchStepDone, Body, BudgetCrossing, BudgetLevel, CriterionEvidence,
    DecidedBy, DecisionTier, ErrorSide, GatedRef, Provider, RateLimit, RunError, RunPhase,
    RunPhaseName, RunSession, RunStall, RunStatusSet, SandboxDecision, SandboxVerdict, Usage,
    UsageQuality, UsageSource, UtcMillis, WriterInfo,
};
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::run_verbs::{RUN, TestResult, document, eawf, managed_repo, run, stand_in_hub};

/// A Run whose records must never show in those of [`RUN`].
const OTHER: &str = "RUN-00000002";

/// 2027-01-14T09:00:00.000Z.
const START_MS: u64 = 1_799_917_200_000;

/// A clock that moves one second with each record.
#[derive(Debug, Clone)]
struct Ticking(Rc<Cell<u64>>);

impl Clock for Ticking {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.0.get())
    }
}

/// Writes `bodies` into the log of the managed repository `root`, the
/// first at one second past nine and each next one a second later.
fn write_records(root: &Path, bodies: Vec<Body>) -> TestResult {
    let repo = Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    };
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test")?,
    };
    let clock = Ticking(Rc::new(Cell::new(START_MS)));
    let mut log = Log::with_clock(&repo, "ABC".parse()?, writer, clock.clone(), |_| {})?;
    for body in bodies {
        clock.0.set(clock.0.get() + 1000);
        log.append(NewRecord {
            actor: "hub".to_owned(),
            body,
        })?;
    }
    Ok(())
}

/// The hub's answer for a Run that is running and has no further fact.
fn running(_request: &Value) -> TestResult<Value> {
    Ok(serde_json::to_value(RouteProjection {
        route: "run.detail".to_owned(),
        cursor: "0".to_owned(),
        rows: vec![ProjectionRow {
            key: RUN.to_owned(),
            urn: None,
            collection: "run".to_owned(),
            revision: 1,
            status: TruthField::status(Some("RUNNING"), None, 1),
            title: None,
            parent_key: None,
            assignee_ref: None,
            suspension_reason: None,
            facts: std::collections::BTreeMap::new(),
        }],
    })?)
}

/// Writes `bodies` and returns what `run show` prints in text, without the
/// hub's line, and its `activity` in JSON.
fn shown(bodies: Vec<Body>) -> TestResult<(String, Value)> {
    let repo = TempDir::new()?;
    managed_repo(repo.path())?;
    write_records(repo.path(), bodies)?;
    let home = TestHome::new()?;
    let hub = stand_in_hub(&home, 2, running)?;
    let text = run(eawf(&home, repo.path(), &["run", "show", RUN]))?;
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let json = run(eawf(&home, repo.path(), &["--json", "run", "show", RUN]))?;
    assert_eq!(json.status.code(), Some(0), "{json:?}");
    hub.join().map_err(|_| "the hub thread panicked")??;
    let text = String::from_utf8(text.stdout)?;
    let text = text
        .strip_prefix(&format!("run  {RUN}  RUNNING  \n"))
        .ok_or_else(|| format!("no hub line: {text}"))?;
    Ok((
        text.to_owned(),
        document(&json)?["result"]["activity"].take(),
    ))
}

/// A reading of `input`, `output`, 100 cached and 10 written tokens.
fn usage(run: &str, model: &str, input: u64, output: u64) -> TestResult<Usage> {
    Ok(Usage {
        run: run.parse()?,
        lane: "0".to_owned(),
        model: model.to_owned(),
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: 100,
        cache_write_5m_tokens: 0,
        cache_write_1h_tokens: 10,
        cache_write_unclassed_tokens: 0,
        reasoning_tokens: 0,
        usage_source: UsageSource::ProviderReceipt,
        is_cumulative: false,
        quality: UsageQuality::Measured,
    })
}

/// A silence of `run` from `started_at`, measured `gap_ms` later.
fn stall(run: &str, started_at: &str, gap_ms: u64) -> TestResult<Body> {
    Ok(Body::RunStall(RunStall {
        run: run.parse()?,
        started_at: UtcMillis::try_from(started_at.to_owned())?,
        ended_at: UtcMillis::try_from("2027-01-14T10:30:00.000Z".to_owned())?,
        gap_ms,
    }))
}

fn decision(run: &str, verdict: SandboxVerdict, rule: &str, target: &str) -> TestResult<Body> {
    Ok(Body::SandboxDecision(SandboxDecision {
        run: run.parse()?,
        activity: Activity::Implement,
        job: None,
        tier: DecisionTier::Rule,
        decision: verdict,
        rule_id: rule.to_owned(),
        class: "egress".to_owned(),
        target_class: target.to_owned(),
        decided_by: DecidedBy::Rule,
        scope: None,
        policy_digest: format!("sha256:{}", "a".repeat(64)).try_into()?,
    }))
}

fn error(run: &str, code: &str, message: &str) -> TestResult<Body> {
    Ok(Body::RunError(RunError {
        run: run.parse()?,
        code: code.to_owned(),
        class: ErrorSide::Hub,
        message: message.to_owned(),
        diagnostic_ref: None,
    }))
}

/// The applied plan that declares the Task `ABC-0001` with `gates`, all
/// named by its one criterion.
fn plan(gates: &[&str]) -> TestResult<Body> {
    let declared: Vec<Value> = gates
        .iter()
        .map(|id| json!({"id": id, "argv": ["just", "test"]}))
        .collect();
    Ok(Body::PlanApplied(serde_json::from_value(json!({
        "plan": "PRV-0001",
        "milestone": {
            "key": "MLS-0001",
            "track": "TRK-CORE",
            "title": "t",
            "description": "",
            "status": "ACTIVE",
        },
        "batches": [
            {"key": "BAT-0001", "milestone": "MLS-0001", "status": "PLANNED", "title": "b"},
        ],
        "tasks": [{
            "key": "ABC-0001",
            "title": "t",
            "kind": "feature",
            "origin": null,
            "intent": "i",
            "criteria": [{"id": "c1", "text": "x", "gate_ids": gates}],
            "write_claims": ["src/"],
            "batch": "BAT-0001",
            "gates": declared,
            "status": "PLANNED",
        }],
        "cancelled": [],
    }))?))
}

/// The path of the evidence file `name` of `run`.
fn evidence_path(run: &str, name: &str) -> String {
    format!("evidence/{run}/ABC-0001/{name}.txt")
}

/// The record of the evidence file `name` of `run`, its digest all `digit`.
fn evidence(run: &str, name: &str, digit: &str) -> TestResult<Body> {
    Ok(Body::CriterionEvidence(CriterionEvidence {
        task: "ABC-0001".parse()?,
        criterion: "c1".parse()?,
        path: evidence_path(run, name).try_into()?,
        sha256: format!("sha256:{}", digit.repeat(64)).try_into()?,
    }))
}

/// The step that says how the gates of `run` ended, with those that failed.
fn gated(run: &str, passed: bool, failed: &[&str]) -> TestResult<Body> {
    Ok(Body::BatchStep(BatchStep {
        batch: "BAT-0001".parse()?,
        task: Some("ABC-0001".parse()?),
        run: Some(run.parse()?),
        step: BatchStepDone::Gated(GatedRef {
            commit: Some("c".repeat(40).try_into()?),
            passed,
            failed: failed.iter().map(|&id| id.to_owned()).collect(),
        }),
        at: UtcMillis::try_from("2027-01-14T09:00:00.000Z".to_owned())?,
    }))
}

/// An auditor Run has a folder for each Task of its Batch.
#[test]
fn shows_no_evidence_from_the_folder_of_another_task() -> TestResult {
    let file = |task: &str| format!("evidence/{RUN}/{task}/G-01.txt");
    let cited = |path: String| -> TestResult<Body> {
        Ok(Body::CriterionEvidence(CriterionEvidence {
            task: "ABC-0001".parse()?,
            criterion: "c1".parse()?,
            path: path.try_into()?,
            sha256: format!("sha256:{}", "a".repeat(64)).try_into()?,
        }))
    };

    let (text, _) = shown(vec![
        plan(&["G-01"])?,
        cited(file("ABC-0001"))?,
        cited(file("ABC-0002"))?,
        gated(RUN, true, &[])?,
    ])?;

    assert!(text.contains(&file("ABC-0001")), "{text}");
    assert!(!text.contains(&file("ABC-0002")), "{text}");
    Ok(())
}

#[test]
fn shows_usage_budget_stalls_errors_and_grouped_denials() -> TestResult {
    let mut bodies = vec![
        // Two silences: the first measured twice and over with the usage
        // after it, the second open, as a denial proves no worker heard.
        stall(RUN, "2027-01-14T08:00:00.000Z", 600_000)?,
        stall(RUN, "2027-01-14T08:00:00.000Z", 1_200_000)?,
        Body::Usage(usage(RUN, "model-a", 1000, 50)?),
        // The same turn's second model.
        Body::Usage(usage(RUN, "model-b", 200, 5)?),
        Body::Usage(usage(OTHER, "model-a", 7_000_000, 7)?),
        Body::BudgetCrossing(BudgetCrossing {
            run: RUN.parse()?,
            level: BudgetLevel::Exhausted,
            cap: 5000,
            spent: 5100,
        }),
        error(RUN, "first", "an earlier error")?,
        error(RUN, "gate\u{202e}_shut", "the \u{1b}gate\u{202e}\nis\rshut")?,
        error(RUN, "worker_error_output", "printed with the hub's facts")?,
        error(OTHER, "other", "another Run's error")?,
        stall(RUN, "2027-01-14T09:10:00.500Z", 612_900)?,
    ];
    // 25 denials of three rules: the last of each at seconds 34, 35 and 36.
    for index in 0..25 {
        let rule = ["rule.a", "rule.b", "rule.c"][index % 3];
        bodies.push(decision(RUN, SandboxVerdict::Deny, rule, "public_host")?);
    }
    bodies.push(decision(
        OTHER,
        SandboxVerdict::Deny,
        "rule.z",
        "public_host",
    )?);
    for _ in 0..2 {
        bodies.push(decision(
            RUN,
            SandboxVerdict::Allow,
            "rule.d",
            "public_host",
        )?);
    }
    // Two gates, and another Run of the same Task.
    bodies.extend([
        plan(&["G-01", "G-02"])?,
        evidence(RUN, "G-01", "a")?,
        evidence(RUN, "G-02", "b")?,
        gated(RUN, false, &["G-02"])?,
        evidence(OTHER, "G-01", "d")?,
        gated(OTHER, false, &["G-01"])?,
    ]);

    let (text, activity) = shown(bodies)?;

    assert_eq!(
        text,
        "usage: in 1220, cached 200, out 55, total 1475 tokens; turns 1\n\
         budget: exhausted, 5100 of 5000 in-flight tokens of all live Runs\n\
         stall: 2027-01-14T08:00:00.000Z, at least 1200 s\n\
         stall: 2027-01-14T09:10:00.500Z, at least 612 s, no end recorded\n\
         last error: gate\u{fffd}_shut: the \u{fffd}gate\u{fffd}\n  is shut\n\
         gate G-01: passed, evidence evidence/RUN-00000001/ABC-0001/G-01.txt\n\
         gate G-02: failed, evidence evidence/RUN-00000001/ABC-0001/G-02.txt\n\
         denied: rule.a  egress  public_host  9 times, last 2027-01-14T09:00:36.000Z\n\
         denied: rule.c  egress  public_host  8 times, last 2027-01-14T09:00:35.000Z\n\
         denied: rule.b  egress  public_host  8 times, last 2027-01-14T09:00:34.000Z\n\
         allowed: 2 requests\n"
    );
    let count = |name: &str| activity[name].as_array().map(Vec::len);
    assert_eq!(count("decisions"), Some(27), "{activity}");
    assert_eq!(count("errors"), Some(3), "{activity}");
    assert_eq!(count("budget"), Some(1), "{activity}");
    assert_eq!(count("stalls"), Some(2), "{activity}");
    for (index, over) in [(0, true), (1, false)] {
        let stall = &activity["stalls"][index];
        assert_eq!(stall["over"], over, "{stall}");
        assert_eq!(stall["measured_at"], "2027-01-14T10:30:00.000Z", "{stall}");
        assert!(stall.get("ended_at").is_none(), "{stall}");
    }
    let totals = &activity["usage"];
    assert_eq!(totals["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(totals["input_tokens"], 1200, "{totals}");
    assert_eq!(totals["cache_write_tokens"], 20, "{totals}");
    assert_eq!(activity["decisions"][0]["record"]["rule_id"], "rule.a");
    assert_eq!(activity["decisions"][0]["at"], "2027-01-14T09:00:12.000Z");
    assert_eq!(
        activity["gates"],
        json!({
            "at": "2027-01-14T09:00:43.000Z",
            "commit": "c".repeat(40),
            "result": "failed",
            "rows": [
                {
                    "id": "G-01",
                    "passed": true,
                    "evidence": {
                        "path": evidence_path(RUN, "G-01"),
                        "sha256": format!("sha256:{}", "a".repeat(64)),
                    },
                },
                {
                    "id": "G-02",
                    "passed": false,
                    "evidence": {
                        "path": evidence_path(RUN, "G-02"),
                        "sha256": format!("sha256:{}", "b".repeat(64)),
                    },
                },
            ],
        })
    );
    Ok(())
}

#[test]
fn shows_a_run_without_activity_as_not_reported() -> TestResult {
    let unavailable = Usage {
        quality: UsageQuality::Unavailable,
        ..usage(RUN, "model-a", 0, 0)?
    };
    for bodies in [Vec::new(), vec![Body::Usage(unavailable)]] {
        let (text, activity) = shown(bodies)?;
        assert_eq!(text, "usage: not reported\n");
        assert!(activity["usage"].is_null(), "{activity}");
        assert!(activity["gates"].is_null(), "{activity}");
        for name in ["budget", "stalls", "errors", "decisions"] {
            assert_eq!(activity[name], json!([]), "{name}");
        }
    }
    Ok(())
}

#[test]
fn shows_the_last_cumulative_reading_and_marks_an_estimate() -> TestResult {
    let mut bodies = Vec::new();
    // The repeated total is no further reply.
    for input in [100, 300, 300] {
        bodies.push(Body::Usage(Usage {
            is_cumulative: true,
            quality: UsageQuality::Estimated,
            reasoning_tokens: 4,
            ..usage(RUN, "model-a", input, 1)?
        }));
    }
    let (text, _) = shown(bodies)?;
    assert_eq!(
        text,
        "usage: in 310, cached 100, out 5, total 415 tokens; turns 2; estimated\n"
    );
    Ok(())
}

#[test]
fn shows_twenty_denial_groups_and_counts_the_rest() -> TestResult {
    for (groups, more) in [(20, None), (21, Some("and 1 more"))] {
        let bodies = (0..groups)
            .map(|index| {
                decision(
                    RUN,
                    SandboxVerdict::Deny,
                    "rule.a",
                    &format!("class_{index}"),
                )
            })
            .collect::<TestResult<Vec<_>>>()?;
        let (text, activity) = shown(bodies)?;
        let denied = text.lines().filter(|line| line.starts_with("denied: "));
        assert_eq!(denied.count(), 20, "{text}");
        let last = text.lines().last().filter(|line| line.starts_with("and "));
        assert_eq!(last, more, "{text}");
        assert_eq!(activity["decisions"].as_array().map(Vec::len), Some(groups));
    }
    Ok(())
}

#[test]
fn shows_a_stall_as_over_after_each_record_that_ends_it() -> TestResult {
    let ends = |run: &str| -> TestResult<Vec<Body>> {
        Ok(vec![
            Body::Usage(usage(run, "model-a", 1, 1)?),
            Body::RateLimit(RateLimit {
                run: run.parse()?,
                provider: Provider::Claude,
                window: "primary".to_owned(),
                used_percent: None,
                status: None,
                resets_at: None,
            }),
            Body::RunPhase(RunPhase {
                run: run.parse()?,
                phase: RunPhaseName::FirstEvent,
                hello: None,
            }),
            Body::RunSession(RunSession {
                run: run.parse()?,
                provider_session: "session-1".to_owned(),
            }),
            Body::RunStatus(RunStatusSet::moved(
                run.parse()?,
                RunStatus::Cancelled,
                None,
            )),
        ])
    };
    for (run, line) in [
        (RUN, "stall: 2027-01-14T08:00:00.000Z, at least 600 s"),
        // Another Run's record says nothing of this one.
        (
            OTHER,
            "stall: 2027-01-14T08:00:00.000Z, at least 600 s, no end recorded",
        ),
    ] {
        for end in ends(run)? {
            let kind = end.kind();
            let (text, activity) =
                shown(vec![stall(RUN, "2027-01-14T08:00:00.000Z", 600_000)?, end])?;
            assert_eq!(text.lines().nth(1), Some(line), "{kind} of {run}");
            assert_eq!(activity["stalls"][0]["over"], run == RUN, "{kind} of {run}");
        }
    }
    Ok(())
}

#[test]
fn counts_one_allowed_request_in_the_singular() -> TestResult {
    let (text, _) = shown(vec![decision(
        RUN,
        SandboxVerdict::Allow,
        "rule.a",
        "public_host",
    )?])?;
    assert_eq!(text, "usage: not reported\nallowed: 1 request\n");
    Ok(())
}

/// The lines of `text` about gates.
fn gate_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("gate"))
        .collect()
}

#[test]
fn shows_only_the_last_result_of_gates_that_ran_twice() -> TestResult {
    let twice = |first: Body, last: Body| -> TestResult<(String, Value)> {
        shown(vec![
            plan(&["G-01", "G-02"])?,
            evidence(RUN, "G-01", "a")?,
            evidence(RUN, "G-02", "a")?,
            first,
            evidence(RUN, "G-01", "b")?,
            evidence(RUN, "G-02", "b")?,
            last,
        ])
    };
    let not_run = || error(RUN, "gates_not_run", "gates_not_run: no jail");
    let first = "gate G-01: failed, evidence evidence/RUN-00000001/ABC-0001/G-01.txt";
    let first_passed = "gate G-01: passed, evidence evidence/RUN-00000001/ABC-0001/G-01.txt";
    let second = "gate G-02: passed, evidence evidence/RUN-00000001/ABC-0001/G-02.txt";
    for before in [gated(RUN, false, &["G-01"])?, not_run()?] {
        let (text, activity) = twice(before, gated(RUN, true, &[])?)?;
        assert_eq!(gate_lines(&text), [first_passed, second]);
        let rows = &activity["gates"]["rows"];
        assert_eq!(rows.as_array().map(Vec::len), Some(2), "{rows}");
        let digest = format!("sha256:{}", "b".repeat(64));
        assert_eq!(rows[0]["evidence"]["sha256"], digest, "{rows}");
    }
    let (text, _) = twice(gated(RUN, true, &[])?, gated(RUN, false, &["G-01"])?)?;
    assert_eq!(gate_lines(&text), [first, second]);
    // A run of the gates without a result takes the place of an earlier one.
    let (text, activity) = twice(gated(RUN, false, &["G-01"])?, not_run()?)?;
    assert_eq!(
        gate_lines(&text),
        ["gates: no result recorded; the error gates_not_run says why"]
    );
    assert!(text.contains("last error: gates_not_run: "), "{text}");
    assert_eq!(activity["gates"]["result"], "not_run", "{activity}");
    assert_eq!(activity["gates"]["rows"], json!([]), "{activity}");
    Ok(())
}

#[test]
fn shows_the_gates_of_the_plan_in_force_when_they_ran() -> TestResult {
    let (text, activity) = shown(vec![
        plan(&["G-00"])?,
        plan(&["G-01", "G-02"])?,
        gated(RUN, false, &["G-02"])?,
        plan(&["G-01", "G-02", "G-03"])?,
    ])?;
    assert_eq!(
        gate_lines(&text),
        [
            "gate G-01: passed, evidence not recorded",
            "gate G-02: failed, evidence not recorded",
        ]
    );
    let rows = activity["gates"]["rows"].as_array().map(Vec::len);
    assert_eq!(rows, Some(2), "{activity}");
    Ok(())
}

#[test]
fn shows_gates_whose_result_has_no_rows_to_name() -> TestResult {
    for (declared, passed, line) in [
        (&[][..], true, "gates: none ran, the Task declares none"),
        // A line of an earlier release names no failed gate.
        (
            &["G-01"][..],
            false,
            "gates: failed, the log does not name which",
        ),
    ] {
        let (text, activity) = shown(vec![plan(declared)?, gated(RUN, passed, &[])?])?;
        assert_eq!(gate_lines(&text), [line]);
        assert_eq!(activity["gates"]["rows"], json!([]), "{activity}");
    }
    Ok(())
}

#[test]
fn keeps_a_gate_id_on_its_line_and_finds_its_evidence() -> TestResult {
    let long = "x".repeat(200);
    let forged = "a b\ngate G: passed\u{1b}";
    let (text, _) = shown(vec![
        plan(&[forged, &long, "bare"])?,
        evidence(RUN, "a%20b%0agate%20G%3a%20passed%1b", "a")?,
        evidence(
            RUN,
            &format!(
                "{}%.{}",
                &long[..114],
                eawf_store::log::sha256_hex(long.as_bytes())
            ),
            "b",
        )?,
        gated(RUN, false, &[forged])?,
    ])?;
    let lines = gate_lines(&text);
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(
        lines[0],
        "gate a b gate G: passed\u{fffd}: failed, evidence \
         evidence/RUN-00000001/ABC-0001/a%20b%0agate%20G%3a%20passed%1b.txt"
    );
    let second = format!("gate {long}: passed, evidence evidence/RUN-00000001/ABC-0001/");
    assert!(lines[1].starts_with(&second), "{text}");
    assert_eq!(lines[2], "gate bare: passed, evidence not recorded");
    Ok(())
}
