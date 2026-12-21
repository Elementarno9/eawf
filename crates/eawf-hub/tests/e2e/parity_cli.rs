//! The parity replay with the CLI: the harness of `tests/parity/` with
//! the built `eawf` and `eawf-hook`, which it builds with Cargo once per
//! process. Every CLI read of the corpus runs with `EAWF_ROOT` at the
//! shadow import of its pre-exchange tree against an in-process hub
//! serving it, and the replay of the corpus named by the `EAWF_PARITY_*`
//! variables writes the report the gate lane uploads.

#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/cli.rs"]
mod cli;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/compare.rs"]
mod compare;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/corpus.rs"]
mod corpus;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/hub.rs"]
mod hub;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/mapping.rs"]
mod mapping;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/normalise.rs"]
mod normalise;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/replay.rs"]
mod replay;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/report.rs"]
mod report;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/sha256.rs"]
mod sha256;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/shapes.rs"]
mod shapes;
#[allow(dead_code, reason = "the harness serves the parity target too")]
#[path = "../parity/support.rs"]
mod support;

use std::fs;

use anyhow::{Result, ensure};
use eawf_model::operations::OPERATIONS;
use serde_json::{Value, json};

use cli::{Eawf, Verb};
use corpus::{CorpusError, Exchange, Surface};
use mapping::Rules;
use replay::Replay;
use report::{DifferenceClass, ExchangeClass, Report};
use support::{
    RECORDING, Scratch, assert_adds_up, corpus_errors, lookup, refused, replay_of, rewrite_mapping,
    rewrite_record,
};

/// The `eawf` of this workspace, built once per process.
fn eawf() -> Result<&'static Eawf> {
    Eawf::built().map_err(anyhow::Error::msg)
}

#[test]
fn parity_replay_reads_compares_every_rpc_read_and_serves_no_mutation() -> Result<()> {
    let replay = Replay::from_env(|name| std::env::var_os(name))?;
    let report = replay.run(Some(eawf()?))?;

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
        match served_as(exchange, &rules)? {
            Served::Read => {
                reads += 1;
                assert!(compared, "the read {} was not served", row.exchange);
            }
            Served::Probe => assert!(compared, "the probe {} was not sent", row.exchange),
            Served::CliRead => assert!(compared, "the CLI read {} was not run", row.exchange),
            Served::Mutation | Served::CliSkipped => {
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
fn parity_replay_cli_runs_every_cli_read_of_the_committed_subset_with_no_unexplained_difference()
-> Result<()> {
    let scratch = Scratch::new("cli")?;
    let report = Replay::from_env(lookup(&[(
        "EAWF_PARITY_REPORT",
        &scratch.0.join("report.json"),
    )]))?
    .run(Some(eawf()?))?;
    let class = |id: &str| {
        report
            .exchanges
            .iter()
            .find(|exchange| exchange.exchange == id)
            .map(|exchange| exchange.class)
    };
    // status, hub ping (recorded as daemon ping) and cc statusline.
    for id in ["F1-X002", "F1-X004", "F1-X037"] {
        let found = class(id);
        assert!(
            matches!(found, Some(ExchangeClass::Equal | ExchangeClass::Intended)),
            "{id}: {found:?}"
        );
    }
    // init and track create mutate; paths local has no handler yet.
    for id in ["F1-X001", "F1-X019", "F2-X002", "F2-X003", "F2-X004"] {
        assert_eq!(class(id), Some(ExchangeClass::NotServed), "{id}");
    }
    let unexplained: Vec<(&str, &str)> = report
        .exchanges
        .iter()
        .flat_map(|exchange| {
            exchange
                .differences
                .iter()
                .filter(|difference| difference.class == DifferenceClass::Unexplained)
                .map(|difference| (exchange.exchange.as_str(), difference.path.as_str()))
        })
        .collect();
    assert_eq!(unexplained, Vec::<(&str, &str)>::new());
    assert_eq!(report.unexplained_differences, 0);
    assert_adds_up(&report);
    Ok(())
}

#[test]
fn parity_replay_cli_compares_the_exit_status_and_the_mapped_json_document() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("cli-values")?;
    let recording = scratch.recording(RECORDING);
    rewrite_record(&recording, "F1/X004.json", |record| {
        record["cli"]["exit"] = Value::from(3);
    })?;
    rewrite_record(&recording, "F1/X002.json", |record| {
        record["cli"]["stdout"]["native"]["open_task_count"] = Value::from(2);
    })?;

    let report = replay_of(&scratch)?.run(Some(eawf()?))?;
    let unexplained: Vec<(&str, &str, Option<&Value>, Option<&Value>)> = report
        .exchanges
        .iter()
        .flat_map(|exchange| {
            exchange
                .differences
                .iter()
                .filter(|difference| difference.class == DifferenceClass::Unexplained)
                .map(|difference| {
                    (
                        exchange.exchange.as_str(),
                        difference.path.as_str(),
                        difference.baseline.as_ref(),
                        difference.replay.as_ref(),
                    )
                })
        })
        .collect();
    // The count sits under native in 0.7.4 and under result.native in the
    // 0.1.0 envelope; the mapping moves it there, so the value compares.
    assert_eq!(
        unexplained,
        [
            (
                "F1-X002",
                "cli.stdout.result.native.open_task_count",
                Some(&json!(2)),
                Some(&json!(0))
            ),
            ("F1-X004", "cli.exit", Some(&json!(3)), Some(&json!(0))),
        ]
    );
    assert_eq!(report.unexplained_differences, 2);
    Ok(())
}

#[test]
fn parity_replay_cli_refuses_a_cli_read_whose_tree_the_corpus_lacks() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("cli-no-tree")?;
    let index = scratch.0.join("trees/index.jsonl");
    let kept: String = fs::read_to_string(&index)?
        .lines()
        .filter(|line| !line.contains("\"F1-X002\""))
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(&index, kept)?;

    let errors = refused(&scratch, Some(eawf()?))?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::NoTree { exchange } if exchange == "F1-X002"),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_replay_cli_refuses_a_mapping_naming_a_verb_the_catalogue_lacks() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("cli-unknown-verb")?;
    rewrite_mapping(&scratch, |entries| {
        for entry in entries.iter_mut() {
            if entry["operation_074"] == "eawf daemon ping" {
                entry["rust_operation"] = Value::from("eawf hub pong");
            }
        }
    })?;

    let errors = refused(&scratch, Some(eawf()?))?;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        matches!(&errors[0], CorpusError::UnknownTarget { exchange, rust_operation }
            if exchange == "F1-X004" && rust_operation == "eawf hub pong"),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn parity_replay_cli_classes_verbs_by_the_catalogue_and_the_handler_probe() -> Result<()> {
    let eawf = eawf()?;
    for (verb, class) in [
        ("status", Verb::Read),
        ("hub ping", Verb::Read),
        ("cc statusline", Verb::Read),
        ("track create", Verb::Mutating),
        ("paths local", Verb::NotBuilt),
        ("daemon ping", Verb::Missing),
        ("hub ping now", Verb::Read),
        // A mapped command that names a flag this build does not hold.
        ("run show --transcript", Verb::NotBuilt),
        ("lint path-leak-lint", Verb::Read),
        ("hub", Verb::Missing),
        ("", Verb::Missing),
    ] {
        assert_eq!(eawf.verb(verb)?, class, "{verb:?}");
    }
    Ok(())
}

/// How the replay treats an exchange, judged from the operation index,
/// the verb catalogue and the mapping rather than from the report under
/// test.
enum Served {
    Read,
    Probe,
    Mutation,
    CliRead,
    CliSkipped,
}

fn served_as(exchange: &Exchange, rules: &Rules) -> Result<Served> {
    let row = &exchange.row;
    if row.surface == Surface::Cli {
        let eawf = eawf()?;
        return Ok(
            match eawf.verb(replay::command_of(&row.operation, rules))? {
                Verb::Read => Served::CliRead,
                Verb::Missing | Verb::Mutating | Verb::NotBuilt => Served::CliSkipped,
            },
        );
    }
    let name = rules
        .mapping
        .get(&row.operation)
        .map_or(row.operation.as_str(), |entry| &entry.rust_operation);
    Ok(
        match OPERATIONS.iter().find(|operation| operation.name == name) {
            Some(operation) if operation.mutating => Served::Mutation,
            Some(_) => Served::Read,
            None => Served::Probe,
        },
    )
}
