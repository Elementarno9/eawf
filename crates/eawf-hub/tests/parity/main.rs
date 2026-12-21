//! L4 parity: replays the recorded 0.7.4 corpus against the hub and writes
//! the comparator report the gate lane uploads.
//!
//! Each RPC read of the recording is sent to an in-process hub serving the
//! shadow import of the exchange's pre-exchange tree, and each protocol
//! probe to a hub with an empty home; CLI exchanges and mutating ones,
//! which a shadow refuses, are classed `not_served`. Both records are
//! normalised (rules N0 to N11), the 0.7.4 one rewritten by its mapping
//! entry, and every difference classed by the mapping and the intended
//! rows.
//!
//! `EAWF_PARITY_CORPUS` names a corpus folder laid out as
//! `corpus/<recording>/index.jsonl` plus records, `mapping.json`,
//! `intended.jsonl` and `trees/` (default: the scrubbed subset under
//! `tests/parity/fixtures/`), `EAWF_PARITY_RECORDING` picks the recording
//! (default: the lexically greatest `<date>-<n>`), `EAWF_PARITY_REPORT` the
//! report file (default: `parity/report.json` in the target folder) and
//! `EAWF_PARITY_TRANSPORT` the transport, `socket` or `pipe` (default: the
//! host's endpoint).

mod compare;
mod corpus;
mod hub;
mod mapping;
mod normalise;
mod replay;
mod report;
mod sha256;
mod shapes;

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use eawf_model::operations::OPERATIONS;
use serde_json::{Value, json};

use crate::corpus::{CorpusError, Exchange, Surface};
use crate::hub::HubError;
use crate::mapping::{Declared, RuleKind, Rules};
use crate::normalise::{normalise, untemplate};
use crate::replay::{Replay, ReplayError};
use crate::report::{Change, DifferenceClass, ExchangeClass, Report};

/// The recording the committed subset holds, and its second recording.
const RECORDING: &str = "2026-12-10-7";
const SECOND: &str = "2026-12-10-8";

#[test]
fn parity_replay_reads_compares_every_rpc_read_and_serves_no_mutation() -> Result<()> {
    let replay = Replay::from_env(|name| std::env::var_os(name))?;
    let report = replay.run()?;

    let exchanges = corpus::load(&replay.recording).map_err(corpus_errors)?;
    ensure!(
        !exchanges.is_empty(),
        "the replayed recording holds no exchange"
    );
    assert_eq!(report.exchanges.len(), exchanges.len());
    let rules = Rules::load(&replay.corpus).map_err(corpus_errors)?;
    let mut reads = 0;
    for (exchange, row) in exchanges.iter().zip(&report.exchanges) {
        assert_eq!(row.exchange, exchange.row.exchange);
        let compared = row.class != ExchangeClass::NotServed;
        match served_as(exchange, &rules) {
            Served::Read => {
                reads += 1;
                assert!(compared, "the read {} was not served", row.exchange);
            }
            Served::Probe => assert!(compared, "the probe {} was not sent", row.exchange),
            Served::Mutation | Served::Cli => {
                assert!(!compared, "{} was compared", row.exchange);
                assert!(row.differences.is_empty(), "{}", row.exchange);
            }
        }
    }
    ensure!(reads > 0, "the replayed recording holds no RPC read");

    let written: Report = serde_json::from_str(&fs::read_to_string(&replay.report)?)?;
    assert_adds_up(&written);
    assert_eq!(written.totals.not_served, report.totals.not_served);
    Ok(())
}

#[test]
fn parity_replay_reads_the_committed_subset_by_default() -> Result<()> {
    let scratch = Scratch::new("committed")?;
    let replay = Replay::from_env(lookup(&[(
        "EAWF_PARITY_REPORT",
        &scratch.0.join("report.json"),
    )]))?;
    assert_eq!(replay.corpus, replay::committed_corpus());
    assert_eq!(
        replay.recording,
        replay.corpus.join("corpus").join(RECORDING)
    );

    let report = replay.run()?;
    let rows = index_rows(&replay.recording)?;
    ensure!(
        (1..=20).contains(&rows),
        "the committed subset holds {rows} exchanges"
    );
    let compared: BTreeSet<&str> = report
        .exchanges
        .iter()
        .filter(|exchange| exchange.class != ExchangeClass::NotServed)
        .map(|exchange| exchange.exchange.as_str())
        .collect();
    assert_eq!(
        compared,
        BTreeSet::from(["F1-X004.1", "F1-X077", "F1-X218", "F1-X220", "F1-X221"])
    );
    assert_eq!(report.totals.not_served, u64::try_from(rows)? - 5);
    assert_adds_up(&report);
    Ok(())
}

#[test]
fn parity_replay_reads_refuses_a_tree_whose_digest_differs_from_its_row() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("tree-digest")?;
    let index = scratch.0.join("trees/index.jsonl");
    let text = fs::read_to_string(&index)?;
    let wrong = format!("sha256:{}", "0".repeat(64));
    let first = text.lines().next().context("a tree row")?;
    let mut row: Value = serde_json::from_str(first)?;
    row["tree_sha256"] = Value::from(wrong.as_str());
    fs::write(&index, text.replacen(first, &row.to_string(), 1))?;

    match replay_of(&scratch)?.run() {
        Err(ReplayError::Hub {
            exchange,
            source: HubError::TreeDigest { expected, .. },
        }) => {
            assert_eq!(exchange, "F1-X004.1");
            assert_eq!(expected, wrong);
        }
        other => anyhow::bail!("a tree with another digest replayed: {other:?}"),
    }
    Ok(())
}

#[test]
fn parity_replay_reads_refuses_a_read_whose_tree_the_corpus_lacks() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("no-tree")?;
    let index = scratch.0.join("trees/index.jsonl");
    let kept: String = fs::read_to_string(&index)?
        .lines()
        .filter(|line| !line.contains("F1-X221"))
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(&index, kept)?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::NoTree { exchange } if exchange == "F1-X221"),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_replay_reads_refuses_a_transport_other_than_socket_or_pipe() {
    let refused = Replay::from_env(lookup(&[("EAWF_PARITY_TRANSPORT", Path::new("carrier"))]));
    assert!(
        matches!(&refused, Err(ReplayError::Transport { value }) if value == "carrier"),
        "{refused:?}"
    );
    let named = Replay::from_env(lookup(&[("EAWF_PARITY_TRANSPORT", Path::new("socket"))]));
    assert!(
        matches!(&named, Ok(replay) if replay.transport == hub::Transport::Socket),
        "{named:?}"
    );
}

#[cfg(unix)]
#[test]
fn parity_replay_reads_refuses_the_pipe_on_a_host_without_one() -> Result<()> {
    let scratch = Scratch::new("pipe")?;
    let replay = Replay::from_env(lookup(&[
        ("EAWF_PARITY_TRANSPORT", Path::new("pipe")),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?;
    match replay.run() {
        Err(ReplayError::Hub {
            source: HubError::Unavailable { transport },
            ..
        }) => assert_eq!(transport, hub::Transport::Pipe),
        other => anyhow::bail!("the pipe replayed on Unix: {other:?}"),
    }
    ensure!(
        !scratch.0.join("report.json").exists(),
        "a report was written"
    );
    Ok(())
}

#[test]
fn parity_replay_reads_tree_digest_sorts_by_component_and_skips_git_and_locks() -> Result<()> {
    let scratch = Scratch::new("tree")?;
    let root = &scratch.0;
    for (path, bytes) in [
        ("a-b/f", "x"),
        ("a/b", "y"),
        ("sub/.git/HEAD", "z"),
        ("w.lock", "l"),
        ("sub/k", "k"),
    ] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().context("a parent")?)?;
        fs::write(file, bytes)?;
    }
    // The digest the recording tools compute over the same tree: "a/b"
    // sorts before "a-b/f" by component, though not by string.
    assert_eq!(
        hub::tree_digest(root)?,
        "sha256:78d4b072f26b6e9acd37cc91e5f2403f17cf74d02acf03f14396254fcefac4c3"
    );
    Ok(())
}

#[test]
fn parity_normaliser_classes_the_second_recording_of_the_committed_subset_equal() -> Result<()> {
    let (baseline, second) = recordings()?;
    assert_eq!(baseline.len(), second.len());

    let report = compare::recordings(&baseline, &second, &Rules::default());
    for exchange in &report.exchanges {
        assert_eq!(
            exchange.class,
            ExchangeClass::Equal,
            "{}: {:?}",
            exchange.exchange,
            exchange.differences
        );
    }
    assert_eq!(report.totals.equal, u64::try_from(baseline.len())?);
    assert_eq!(report.unexplained_differences, 0);

    // Without the normaliser every pair differs: the rules do the work.
    for (left, right) in baseline.iter().zip(&second) {
        let mut raw = Vec::new();
        compare::diff(
            &untemplate(&left.record),
            &untemplate(&right.record),
            "",
            &mut raw,
        );
        assert!(!raw.is_empty(), "{} is equal raw", left.row.exchange);
    }
    Ok(())
}

#[test]
fn parity_normaliser_reports_a_planted_change_unexplained_with_its_path_and_both_values()
-> Result<()> {
    let (baseline, mut second) = recordings()?;
    let planted = second
        .iter_mut()
        .find(|exchange| exchange.row.exchange == "F1-X077")
        .context("F1-X077 in the second recording")?;
    planted.record["rpc"]["response"]["result"]["version"] = Value::from("0.7.5");

    let report = compare::recordings(&baseline, &second, &Rules::default());
    let row = report
        .exchanges
        .iter()
        .find(|exchange| exchange.exchange == "F1-X077")
        .context("F1-X077 in the report")?;
    assert_eq!(row.class, ExchangeClass::Unexplained);
    assert_eq!(row.differences.len(), 1, "{:?}", row.differences);
    let difference = &row.differences[0];
    assert_eq!(difference.path, "rpc.response.result.version");
    assert_eq!(difference.change, Change::Changed);
    assert_eq!(difference.baseline, Some(Value::from("0.7.4")));
    assert_eq!(difference.replay, Some(Value::from("0.7.5")));
    assert_eq!(difference.class, DifferenceClass::Unexplained);
    assert_eq!(difference.reference, None);
    assert_eq!(report.unexplained_differences, 1);
    assert_eq!(report.totals.unexplained, 1);
    Ok(())
}

#[test]
fn parity_normaliser_takes_the_first_matching_value_rule_in_spec_order() {
    let hex64 = "0123456789abcdef".repeat(4);
    let cases = [
        // N10 before N3: a log line stays volatile, an object in it does not.
        (
            json!({"cli": {"stdout": {"result": {"lines": [{"pid": 7}, 3]}}}}),
            json!({"cli": {"stdout": {"result": {"lines": [{"pid": "<pid>"}, "<volatile>"]}}}}),
        ),
        // N3 before N2: an integer under a key ending in _pid.
        (
            json!({"duration_pid": 12, "pid": 3, "pid_note": 4}),
            json!({"duration_pid": "<pid>", "pid": "<pid>", "pid_note": 4}),
        ),
        // N9: a counter, or a string of digits; not a negative number.
        (
            json!({"cursor": "42", "canonical_sequence": 9, "last_sequence": -1}),
            json!({"cursor": "<sequence>", "canonical_sequence": "<sequence>", "last_sequence": -1}),
        ),
        // N2: numbers only.
        (
            json!({"uptime_seconds": 3.7, "elapsed": true, "wait_ms": 5}),
            json!({"uptime_seconds": "<duration>", "elapsed": true, "wait_ms": "<duration>"}),
        ),
        // N1: a date-time anywhere, any non-empty string under a time key.
        (
            json!({"note": "2026-12-10T19:25:56.457787+00:00", "started_at": "soon",
                   "until": "", "backup": "2026-12-10T17-39-20Z", "at": "x", "chat": "x"}),
            json!({"note": "<time>", "started_at": "<time>", "until": "",
                   "backup": "<time>", "at": "<time>", "chat": "x"}),
        ),
        // N5 and N4.
        (
            json!([
                format!("sha256:{hex64}"),
                hex64,
                &hex64[..40],
                &hex64[..32],
                "1812593a-d1e4-4539-a1dd-ac05bc566bd4",
                "REG-7d2253773469",
                "gen-45180b699cb576da",
                format!("evt-{}", &hex64[..32]),
                format!("repair-key-{hex64}"),
                "1577103@2026-12-10T19:25:56.45+00:00",
            ]),
            json!([
                "<sha256>",
                "<hex64>",
                "<git-oid>",
                "<hex32>",
                "<uuid>",
                "<event-id>",
                "<generated-id>",
                "<event-id>",
                "<prefixed-hex64>",
                "<daemon-instance>"
            ]),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(normalise(&input), expected, "{input}");
    }
}

#[test]
fn parity_normaliser_replaces_context_folders_longest_first() {
    let record = json!({
        "context": {"root": "/p/F1/repo", "base": "/p/F1", "home": "", "runtime": "/p/F1-rt"},
        "cli": {"stdout": {"path": "/p/F1/repo/x and /p/F1/y and /p/F1-rt/s"}},
    });
    assert_eq!(
        normalise(&record),
        json!({"cli": {"stdout": {"path": "<root>/x and <base>/y and <runtime>/s"}}})
    );
}

#[test]
fn parity_normaliser_applies_inline_shapes_only_above_20_characters() {
    // 20 characters with a 12-hex id inside: left as is.
    let short = "id 0123456789ab now.";
    // 21 characters: the clock time and the id are replaced.
    let long = "at 17:39 0123456789ab";
    let dated = "built 2026-12-10, id 0123456789ab, 3s old, silent 42s";
    let embedded = r#"{"uptime_seconds": 3.5, "name": "x"}"#;
    let key = format!("CND-{}", "1812593a-d1e4-4539-a1dd-ac05bc566bd4");
    let record = json!({
        "short": short, "long": long, "dated": dated, "embedded": embedded,
        "keyed": {key: 1, "short-key": 2},
        "padded": "first line   \nsecond line\t\nthird",
    });
    let expected = json!({
        "short": short, "long": "at <clock> <hex12>",
        "dated": "built <date>, id <hex12>, <age> old, silent <duration>",
        "embedded": r#"{"uptime_seconds": "<duration>", "name": "x"}"#,
        "keyed": {"CND-<uuid>": 1, "short-key": 2},
        "padded": "first line\nsecond line\nthird",
    });
    assert_eq!(short.chars().count(), 20);
    assert_eq!(long.chars().count(), 21);
    assert_eq!(normalise(&record), expected);
}

#[test]
fn parity_normaliser_drops_the_envelope_sorts_unordered_lists_and_anchors_a_create() {
    let record = json!({
        "operation": "domain.track.create",
        "recorded_at": "2026-12-10T19:25:56Z", "eawf": {"version": "0.7.4"},
        "fixture": {"id": "F1", "tree_sha256": "sha256:x"},
        "template": {"argv": ["eawf"]},
        "cli": {"argv": ["eawf", "--expected-revision", "7"], "stderr": "noise",
                "stdout": {"warnings": ["b", "a"], "items": ["b", "a"]}},
        "rpc": {"request": {"id": 1, "params": {"expected_revision": 7}}, "response": {"id": 1}},
    });
    assert_eq!(
        normalise(&record),
        json!({
            "operation": "domain.track.create",
            "fixture": {"id": "F1"},
            "cli": {"argv": ["eawf", "--expected-revision", "<sequence>"],
                    "stdout": {"warnings": ["a", "b"], "items": ["b", "a"]}},
            "rpc": {"request": {"params": {"expected_revision": "<sequence>"}}, "response": {}},
        })
    );
}

#[test]
fn parity_normaliser_compares_the_template_in_place_of_the_filled_request() {
    let rpc = json!({
        "surface": "rpc",
        "template": {"params": {"key": "{seq}"}},
        "rpc": {"request": {"method": "m", "params": {"key": 41, "agent_session": "claude"}}},
    });
    assert_eq!(
        untemplate(&rpc)["rpc"]["request"],
        json!({"method": "m", "params": {"key": "{seq}"}})
    );
    let raw = json!({"surface": "rpc", "template": {"raw": "{not json"}, "rpc": {"request": {}}});
    assert_eq!(untemplate(&raw)["rpc"]["request"], json!("{not json"));
    let cli = json!({
        "surface": "cli",
        "template": {"argv": ["eawf", "{rev:T-1}"], "stdin": "{seq}"},
        "cli": {"argv": ["eawf", "3"], "stdin": "4"},
    });
    assert_eq!(
        untemplate(&cli)["cli"],
        json!({"argv": ["eawf", "{rev:T-1}"], "stdin": "{seq}"})
    );
    let bare = json!({"surface": "rpc", "rpc": {"request": {"params": {"a": 1}}}});
    assert_eq!(untemplate(&bare), bare);
}

#[test]
fn parity_mapping_rewrites_set_rename_argv_and_drop_before_the_comparison() -> Result<()> {
    let rules = Rules::load(&replay::committed_corpus()).map_err(corpus_errors)?;
    let exchanges = committed()?;

    let stale = find(&exchanges, "F2-X070")?;
    let mapped = compare::expect(&stale.record, &rules, stale.row.kind.as_deref());
    assert_eq!(
        mapped.rust_operation.as_deref(),
        Some("domain.transition.apply")
    );
    assert_eq!(mapped.record["operation"], "domain.transition.apply");
    let request = &mapped.record["rpc"]["request"];
    assert_eq!(request["method"], "domain.transition.apply");
    let params = request["params"].as_object().context("params")?;
    let names: BTreeSet<&str> = params.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "entity",
            "expected_revision",
            "idempotency_key",
            "reason",
            "to"
        ])
    );
    assert_eq!(params["to"], "PLANNED");
    assert_eq!(params["reason"], "fixture-release");
    assert_eq!(
        stale.record["rpc"]["request"]["params"]["urn"], params["entity"],
        "renamed with its value"
    );
    assert!(mapped.declared.contains(&Declared {
        path: "rpc.request.params.actor".to_owned(),
        rule: RuleKind::Drop,
        reference: "spec 23 tables RPC row 179".to_owned(),
    }));

    // A set value naming {exchange} takes the primary's id, and a stale
    // variant's key gains -stale.
    let workspace = find(&exchanges, "F1-X001.2")?;
    let mapped = |kind| compare::expect(&workspace.record, &rules, kind).record;
    let key = "/rpc/request/params/idempotency_key";
    assert_eq!(mapped(None).pointer(key), Some(&json!("parity-F1-X001.2")));
    assert_eq!(
        mapped(Some("stale")).pointer(key),
        Some(&json!("parity-F1-X001.2-stale"))
    );
    assert_eq!(
        mapped(None).pointer("/rpc/response/result/registry_path"),
        None
    );

    let ping = find(&exchanges, "F1-X004")?;
    let mapped = compare::expect(&ping.record, &rules, None);
    assert_eq!(
        mapped.record["cli"]["argv"],
        json!(["eawf", "--json", "hub", "ping"])
    );
    assert_eq!(mapped.rust_operation.as_deref(), Some("eawf hub ping"));

    // No entry: the record as N8 leaves it.
    let unmapped = find(&exchanges, "F1-X077")?;
    let mapped = compare::expect(&unmapped.record, &rules, None);
    assert_eq!(mapped.record, untemplate(&unmapped.record));
    assert!(mapped.declared.is_empty());
    Ok(())
}

#[test]
fn parity_mapping_classes_added_and_equivalent_differences_intended() -> Result<()> {
    let rules = Rules::load(&replay::committed_corpus()).map_err(corpus_errors)?;
    let exchanges = committed()?;

    let workspace = find(&exchanges, "F1-X001.2")?;
    let mut replayed = compare::expect(&workspace.record, &rules, None).record;
    replayed["rpc"]["response"]["result"]["replayed"] = Value::from(false);
    let row = compare::exchange(workspace, &replayed, &rules);
    assert_eq!(row.class, ExchangeClass::Intended, "{:?}", row.differences);
    assert_eq!(row.differences.len(), 1);
    assert_eq!(row.differences[0].path, "rpc.response.result.replayed");
    assert_eq!(row.differences[0].change, Change::Added);
    assert_eq!(
        row.differences[0].reference.as_deref(),
        Some("spec 23 tables RPC row 233")
    );
    assert!(!row.mapped.is_empty());

    let release = find(&exchanges, "F2-X068")?;
    let mut replayed = compare::expect(&release.record, &rules, None).record;
    normalise::remove(&mut replayed, "template");
    replayed["rpc"]["request"]["params"]["entity"] = Value::from("PRFB-0002");
    replayed["rpc"]["response"]["result"]["status"] = Value::from("refused");
    let row = compare::exchange(release, &replayed, &rules);
    assert_eq!(row.class, ExchangeClass::Unexplained);
    let classes: Vec<(&str, DifferenceClass)> = row
        .differences
        .iter()
        .map(|difference| (difference.path.as_str(), difference.class))
        .collect();
    assert_eq!(
        classes,
        [
            ("rpc.request.params.entity", DifferenceClass::Intended),
            ("rpc.response.result.status", DifferenceClass::Unexplained),
        ]
    );
    Ok(())
}

#[test]
fn parity_mapping_rule_paths_cover_the_path_and_every_path_below_it() {
    for (pattern, path, covered) in [
        ("a.b", "a.b", true),
        ("a.b", "a.b.c", true),
        ("a.b", "a.b[0]", true),
        ("a.b", "a.bc", false),
        ("a.b", "a", false),
        ("a[*].b", "a[12].b", true),
        ("a[*].b", "a[].b", false),
        ("a[*].b", "a.b", false),
        ("a.*_at", "a.started_at", true),
        ("a.*_at", "a.b.started_at", false),
        ("*", "anything", true),
        ("", "a", false),
    ] {
        assert_eq!(
            mapping::covers(pattern, path),
            covered,
            "{pattern} on {path}"
        );
    }
}

#[test]
fn parity_mapping_refuses_a_merged_operation_without_an_entry_before_any_comparison() -> Result<()>
{
    let scratch = Scratch::with_committed_corpus("unmapped")?;
    rewrite_mapping(&scratch, |entries| {
        entries.retain(|entry| entry["operation_074"] != "domain.task.release");
    })?;

    let errors = refused(&scratch)?;
    let unmapped: Vec<&str> = errors
        .iter()
        .filter_map(|error| {
            if let CorpusError::Unmapped {
                exchange,
                operation,
            } = error
                && operation == "domain.task.release"
            {
                Some(exchange.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(unmapped, ["F2-X068", "F2-X069", "F2-X070"], "{errors:?}");
    assert_eq!(errors.len(), 3, "{errors:?}");
    Ok(())
}

#[test]
fn parity_mapping_refuses_an_entry_naming_an_operation_the_index_lacks() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("unknown-target")?;
    rewrite_mapping(&scratch, |entries| {
        for entry in entries.iter_mut() {
            if entry["operation_074"] == "registry.update" {
                entry["rust_operation"] = Value::from("repo.adopt");
            }
        }
    })?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::UnknownTarget { exchange, rust_operation }
            if exchange == "F1-X001.1" && rust_operation == "repo.adopt"),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_mapping_refuses_an_intended_row_without_ref() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("intended-ref")?;
    let rows = [
        json!({"operation": "daemon.ping", "path": "a", "reason": "r"}),
        json!({"operation": "daemon.ping", "path": "a", "reason": "r", "ref": "  "}),
        json!({"exchange": "F1-X077", "path": "a", "reason": "r",
               "ref": "replays/2026-12-20/report.json"}),
        json!({"path": "a", "reason": "r", "ref": "spec 23"}),
        json!({"operation": "daemon.ping", "path": "a", "reason": "r", "ref": "spec 23",
               "by": "me"}),
    ];
    let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(scratch.0.join("intended.jsonl"), text)?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 5, "{errors:?}");
    for (error, line) in errors[..3].iter().zip(1..) {
        assert!(
            matches!(error, CorpusError::IntendedWithoutRef { line: found, .. } if *found == line),
            "{errors:?}"
        );
    }
    assert!(
        matches!(&errors[3], CorpusError::IntendedUnscoped { line: 4, .. }),
        "{errors:?}"
    );
    assert!(
        matches!(&errors[4], CorpusError::Intended { line: 5, source, .. }
            if source.classify() == serde_json::error::Category::Data),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_mapping_fills_cwd_from_the_shadow_and_sends_only_json_rpc_members() {
    let shadow = Path::new("shadow-folder");
    let record = json!({
        "surface": "rpc",
        "rpc": {"request": {"jsonrpc": "2.0", "id": 1, "method": "entity.list",
                            "params": {"group": "task"}, "protocol_version": "2"}},
    });
    let added = mapping::Mapped {
        record: record.clone(),
        rust_operation: Some("entity.list".to_owned()),
        declared: vec![Declared {
            path: "rpc.request.params.cwd".to_owned(),
            rule: RuleKind::Added,
            reference: "spec 13".to_owned(),
        }],
    };
    assert_eq!(
        replay::frame(&added, Some(shadow)),
        json!({"jsonrpc": "2.0", "id": 1, "method": "entity.list",
               "params": {"group": "task", "cwd": "shadow-folder"}})
    );
    assert_eq!(
        replay::frame(&added, None)["params"],
        json!({"group": "task"}),
        "no shadow, no cwd"
    );
    let plain = mapping::Mapped {
        record,
        rust_operation: None,
        declared: Vec::new(),
    };
    assert_eq!(
        replay::frame(&plain, Some(shadow))["params"],
        json!({"group": "task"})
    );

    let raw = mapping::Mapped {
        record: json!({"template": {"raw": {"x": 1}}, "rpc": {"request": {"x": 1}}}),
        rust_operation: None,
        declared: Vec::new(),
    };
    assert_eq!(
        replay::frame(&raw, Some(shadow)),
        json!({"x": 1}),
        "a raw frame as written"
    );
}

#[test]
fn parity_corpus_refuses_record_format_2() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("format-2")?;
    let recording = scratch.recording(RECORDING);
    rewrite_record(&recording, "F1/X002.json", |record| {
        record["record_format"] = Value::from(2);
    })?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::RecordFormat { path, found: 2 } if path.ends_with("F1/X002.json")),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_corpus_refuses_unknown_fields_in_records_and_index_rows() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("unknown-field")?;
    let recording = scratch.recording(RECORDING);
    rewrite_record(&recording, "F1/X002.json", |record| {
        record["replayed_by"] = Value::from("rust");
    })?;
    rewrite_record(&recording, "F1/X004.1.json", |record| {
        record["rpc"]["latency"] = Value::from(3);
    })?;
    rewrite_index_row(&recording, "F1/X019.json", |row| {
        row["note"] = Value::from("extra");
    })?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(
        errors
            .iter()
            .any(|error| is_record_data_error(error, "F1/X002.json")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| is_record_data_error(error, "F1/X004.1.json")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, CorpusError::IndexRow { line: 8, .. })),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_corpus_refuses_a_surface_other_than_cli_or_rpc() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("surface")?;
    let recording = scratch.recording(RECORDING);
    rewrite_record(&recording, "F1/X077.json", |record| {
        record["surface"] = Value::from("web");
    })?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        is_record_data_error(&errors[0], "F1/X077.json"),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_corpus_refuses_a_record_whose_digest_differs_from_its_index_row() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("digest")?;
    let record = scratch.recording(RECORDING).join("F2/X068.json");
    let mut bytes = fs::read(&record)?;
    bytes.insert(bytes.len() - 1, b' ');
    fs::write(&record, bytes)?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::Digest { path, .. } if path.ends_with("F2/X068.json")),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_corpus_refuses_a_record_that_disagrees_with_its_index_row() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("inconsistent")?;
    let recording = scratch.recording(RECORDING);
    rewrite_record(&recording, "F1/X002.json", |record| {
        record["exchange"] = Value::from("F1-X003");
    })?;
    rewrite_record(&recording, "F1/X019.json", |record| {
        if let Some(fields) = record.as_object_mut() {
            fields.remove("cli");
        }
    })?;

    let errors = refused(&scratch)?;
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors.iter().any(|error| matches!(
            error,
            CorpusError::Inconsistent {
                field: "exchange",
                ..
            }
        )),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| matches!(error, CorpusError::Inconsistent { field: "cli", .. })),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_report_shape_parses_the_written_report_against_the_closed_shape() -> Result<()> {
    let scratch = Scratch::new("report-shape")?;
    let path = scratch.0.join("nested/report.json");
    Replay::from_env(lookup(&[("EAWF_PARITY_REPORT", &path)]))?.run()?;

    let text = fs::read_to_string(&path)?;
    let report: Report = serde_json::from_str(&text)?;
    ensure!(!report.exchanges.is_empty(), "the report lists no exchange");

    let raw: Value = serde_json::from_str(&text)?;
    assert_eq!(
        keys(&raw)?,
        BTreeSet::from(["exchanges", "totals", "unexplained_differences"])
    );
    assert_eq!(
        keys(&raw["totals"])?,
        BTreeSet::from(["equal", "intended", "not_served", "unexplained"])
    );
    let mut differences = 0;
    for exchange in raw["exchanges"].as_array().context("exchanges is a list")? {
        assert_eq!(
            keys(exchange)?,
            BTreeSet::from([
                "class",
                "differences",
                "exchange",
                "mapped",
                "operation",
                "rust_operation"
            ])
        );
        for difference in exchange["differences"].as_array().context("a list")? {
            differences += 1;
            assert_eq!(
                keys(difference)?,
                BTreeSet::from(["baseline", "change", "class", "path", "ref", "replay"])
            );
        }
    }
    ensure!(
        differences > 0,
        "the committed subset replays with no difference"
    );
    Ok(())
}

#[test]
fn parity_report_shape_refuses_unknown_fields_and_classes() -> Result<()> {
    let scratch = Scratch::new("report-closed")?;
    let path = scratch.0.join("report.json");
    Replay::from_env(lookup(&[("EAWF_PARITY_REPORT", &path)]))?.run()?;
    let written: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;

    let mut extra_field = written.clone();
    extra_field["exchanges"][0]["kind"] = Value::from("schema");
    let mut extra_total = written.clone();
    extra_total["totals"]["skipped"] = Value::from(0);
    let mut unknown_class = written;
    unknown_class["exchanges"][0]["class"] = Value::from("skipped");

    for bad in [extra_field, extra_total, unknown_class] {
        ensure!(
            serde_json::from_value::<Report>(bad).is_err(),
            "an open report shape parsed"
        );
    }
    Ok(())
}

#[test]
fn parity_report_shape_defaults_to_parity_report_json_in_the_target_folder() -> Result<()> {
    let replay = Replay::from_env(|_| None)?;
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("..");
    assert_eq!(replay.report, target.join("parity").join("report.json"));
    Ok(())
}

#[test]
fn parity_local_corpus_replays_the_lexically_greatest_recording_by_default() -> Result<()> {
    let scratch = two_recordings("newest")?;
    let replay = Replay::from_env(lookup(&[
        ("EAWF_PARITY_CORPUS", &scratch.0),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?;
    assert_eq!(replay.recording, scratch.recording(SECOND));

    let report = replay.run()?;
    assert_eq!(report.exchanges.len(), 5);
    assert_eq!(report.totals.not_served, 5);
    Ok(())
}

#[test]
fn parity_local_corpus_replays_the_recording_named_by_eawf_parity_recording() -> Result<()> {
    let scratch = two_recordings("named")?;
    let replay = Replay::from_env(lookup(&[
        ("EAWF_PARITY_CORPUS", &scratch.0),
        ("EAWF_PARITY_RECORDING", Path::new(RECORDING)),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?;
    assert_eq!(replay.recording, scratch.recording(RECORDING));

    let report = replay.run()?;
    assert_eq!(report.exchanges.len(), index_rows(&replay.recording)?);
    Ok(())
}

#[test]
fn parity_local_corpus_refuses_a_corpus_without_a_recording() -> Result<()> {
    let scratch = Scratch::new("empty")?;
    fs::create_dir_all(scratch.0.join("corpus/notes"))?;

    let refused = Replay::from_env(lookup(&[("EAWF_PARITY_CORPUS", &scratch.0)]));
    assert!(
        matches!(&refused, Err(ReplayError::Corpus(errors))
            if matches!(errors[..], [CorpusError::NoRecording { .. }])),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn sha256_digest_matches_the_reference_vectors_at_every_padding_boundary() {
    let vectors: [(&[u8], &str); 7] = [
        (
            b"",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            &[b'a'; 55],
            "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
        ),
        (
            &[b'a'; 56],
            "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
        ),
        (
            &[b'a'; 63],
            "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
        ),
        (
            &[b'a'; 64],
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
        ),
        (
            &[b'a'; 65],
            "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0",
        ),
    ];
    for (message, hex) in vectors {
        assert_eq!(
            sha256::digest(message),
            format!("sha256:{hex}"),
            "{} bytes",
            message.len()
        );
    }
}

/// How the replay treats an exchange, judged from the operation index and
/// the mapping rather than from the report under test.
enum Served {
    Read,
    Probe,
    Mutation,
    Cli,
}

fn served_as(exchange: &Exchange, rules: &Rules) -> Served {
    let row = &exchange.row;
    if row.surface == Surface::Cli {
        return Served::Cli;
    }
    let name = rules
        .mapping
        .get(&row.operation)
        .map_or(row.operation.as_str(), |entry| &entry.rust_operation);
    match OPERATIONS.iter().find(|operation| operation.name == name) {
        Some(operation) if operation.mutating => Served::Mutation,
        Some(_) => Served::Read,
        None => Served::Probe,
    }
}

/// Checks that the report's totals and count of unexplained differences
/// agree with its rows, and each row's class with its differences.
fn assert_adds_up(report: &Report) {
    let count = |class| {
        report
            .exchanges
            .iter()
            .filter(|exchange| exchange.class == class)
            .count() as u64
    };
    assert_eq!(report.totals.equal, count(ExchangeClass::Equal));
    assert_eq!(report.totals.intended, count(ExchangeClass::Intended));
    assert_eq!(report.totals.unexplained, count(ExchangeClass::Unexplained));
    assert_eq!(report.totals.not_served, count(ExchangeClass::NotServed));
    let mut pairs = BTreeSet::new();
    for exchange in &report.exchanges {
        let mut unexplained = false;
        for difference in &exchange.differences {
            match difference.class {
                DifferenceClass::Unexplained => {
                    unexplained = true;
                    pairs.insert((exchange.exchange.as_str(), difference.path.as_str()));
                    assert_eq!(difference.reference, None, "{}", exchange.exchange);
                }
                DifferenceClass::Intended => {
                    assert!(difference.reference.is_some(), "{}", exchange.exchange);
                }
            }
        }
        let consistent = match exchange.class {
            ExchangeClass::Equal | ExchangeClass::NotServed => exchange.differences.is_empty(),
            ExchangeClass::Intended => !exchange.differences.is_empty() && !unexplained,
            ExchangeClass::Unexplained => unexplained,
        };
        assert!(consistent, "{}: {:?}", exchange.exchange, exchange.class);
    }
    assert_eq!(report.unexplained_differences, pairs.len() as u64);
}

/// The committed recording and its second recording.
fn recordings() -> Result<(Vec<Exchange>, Vec<Exchange>)> {
    let second = replay::committed_corpus().join("self-check").join(SECOND);
    Ok((committed()?, corpus::load(&second).map_err(corpus_errors)?))
}

fn committed() -> Result<Vec<Exchange>> {
    let recording = replay::committed_corpus().join("corpus").join(RECORDING);
    corpus::load(&recording).map_err(corpus_errors)
}

fn find<'a>(exchanges: &'a [Exchange], id: &str) -> Result<&'a Exchange> {
    exchanges
        .iter()
        .find(|exchange| exchange.row.exchange == id)
        .with_context(|| format!("{id} in the committed subset"))
}

fn corpus_errors(errors: Vec<CorpusError>) -> anyhow::Error {
    ReplayError::Corpus(errors).into()
}

/// The replay of `scratch`'s corpus, writing its report into it.
fn replay_of(scratch: &Scratch) -> Result<Replay> {
    Ok(Replay::from_env(lookup(&[
        ("EAWF_PARITY_CORPUS", &scratch.0),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?)
}

/// Edits the mapping entries of `scratch`'s corpus.
fn rewrite_mapping(scratch: &Scratch, edit: impl FnOnce(&mut Vec<Value>)) -> Result<()> {
    let path = scratch.0.join("mapping.json");
    let mut entries: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path)?)?;
    edit(&mut entries);
    fs::write(path, serde_json::to_vec_pretty(&entries)?)?;
    Ok(())
}

/// A folder under the target's test scratch root, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    /// Creates an empty folder named after `name` and this process, so
    /// tests running side by side never share one.
    fn new(name: &str) -> Result<Self> {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("parity-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Creates a folder holding a copy of the committed corpus.
    fn with_committed_corpus(name: &str) -> Result<Self> {
        let scratch = Self::new(name)?;
        copy_tree(&replay::committed_corpus(), &scratch.0)?;
        Ok(scratch)
    }

    /// The folder of the recording `name` in this corpus.
    fn recording(&self, name: &str) -> PathBuf {
        self.0.join("corpus").join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A corpus with the committed recording as `2026-12-10-7`, its first five
/// rows as `2026-12-10-8`, and a `notes` folder that is no recording.
fn two_recordings(name: &str) -> Result<Scratch> {
    let scratch = Scratch::with_committed_corpus(name)?;
    let older = scratch.recording(RECORDING);
    let newer = scratch.recording(SECOND);
    copy_tree(&older, &newer)?;
    let index = fs::read_to_string(older.join("index.jsonl"))?;
    let first: String = index
        .lines()
        .take(5)
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(newer.join("index.jsonl"), first)?;
    fs::create_dir_all(scratch.0.join("corpus/notes"))?;
    Ok(scratch)
}

/// Runs the replay of `scratch` and returns the corpus errors it refused
/// with, after checking that no report was written.
fn refused(scratch: &Scratch) -> Result<Vec<CorpusError>> {
    let report = scratch.0.join("report.json");
    match replay_of(scratch)?.run() {
        Err(ReplayError::Corpus(errors)) => {
            ensure!(!report.exists(), "a refused corpus still wrote a report");
            Ok(errors)
        }
        Err(other) => Err(other.into()),
        Ok(_) => anyhow::bail!("the damaged corpus replayed"),
    }
}

fn is_record_data_error(error: &CorpusError, record: &str) -> bool {
    matches!(error, CorpusError::Record { path, source }
        if path.ends_with(record) && source.classify() == serde_json::error::Category::Data)
}

/// An environment of the variables in `pairs` only.
fn lookup(pairs: &[(&str, &Path)]) -> impl Fn(&str) -> Option<OsString> {
    let vars: HashMap<String, OsString> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.as_os_str().to_owned()))
        .collect();
    move |name| vars.get(name).cloned()
}

fn index_rows(recording: &Path) -> Result<usize> {
    Ok(fs::read_to_string(recording.join("index.jsonl"))?
        .lines()
        .count())
}

fn keys(value: &Value) -> Result<BTreeSet<&str>> {
    Ok(value
        .as_object()
        .context("an object")?
        .keys()
        .map(String::as_str)
        .collect())
}

/// Edits the record at `path` of `recording` and rewrites its index row's
/// digest, so the edit reaches the record checks rather than the digest
/// check.
fn rewrite_record(recording: &Path, path: &str, edit: impl FnOnce(&mut Value)) -> Result<()> {
    let file = recording.join(path);
    let mut record: Value = serde_json::from_str(&fs::read_to_string(&file)?)?;
    edit(&mut record);
    let bytes = serde_json::to_vec_pretty(&record)?;
    fs::write(&file, &bytes)?;
    let digest = sha256::digest(&bytes);
    rewrite_index_row(recording, path, |row| row["sha256"] = Value::from(digest))
}

/// Edits the index row of `recording` whose `path` is `path`.
fn rewrite_index_row(recording: &Path, path: &str, edit: impl FnOnce(&mut Value)) -> Result<()> {
    let index = recording.join("index.jsonl");
    let mut edit = Some(edit);
    let mut lines = Vec::new();
    for line in fs::read_to_string(&index)?.lines() {
        let mut row: Value = serde_json::from_str(line)?;
        if row["path"] == path
            && let Some(edit) = edit.take()
        {
            edit(&mut row);
        }
        lines.push(format!("{row}\n"));
    }
    ensure!(edit.is_none(), "no index row names {path}");
    fs::write(index, lines.concat())?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
