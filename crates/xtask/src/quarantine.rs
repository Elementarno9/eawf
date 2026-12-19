//! `cargo xtask quarantine`: filters quarantined tests out of a nextest run.

use std::fs;
use std::process::ExitCode;

use anyhow::{Context, Result};
use serde::Deserialize;

/// The quarantine file, relative to the repository root.
const QUARANTINE_FILE: &str = "tests/quarantine.json";

/// More entries than this turn the gate red until one is fixed.
const MAX_ENTRIES: usize = 10;

/// Arguments of `cargo xtask quarantine`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Print the nextest filterset that leaves every quarantined test out.
    #[arg(long, required = true)]
    filter: bool,
}

/// The quarantine file: the tests left out of the blocking lanes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Quarantine {
    entries: Vec<Entry>,
}

/// One quarantined test.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    dead_code,
    reason = "the filter reads only test_id; the other fields are required so an incomplete entry is refused"
)]
struct Entry {
    test_id: String,
    backlog_ref: String,
    fix_by: String,
    reason: String,
}

/// Runs `cargo xtask quarantine --filter`, reading `tests/quarantine.json`
/// under the current directory.
///
/// Prints `not (test(=<a>) | test(=<b>) ...)` with one `test(=...)` per
/// entry, or `all()` when the file holds no entry.
///
/// Returns exit status 0 after printing the filterset, 1 when the file holds
/// more than 10 entries, or 2 when the file cannot be read or does not have
/// the quarantine shape; a usage error exits 2 from the argument parser.
pub fn run(_args: Args) -> ExitCode {
    let quarantine = match load() {
        Ok(quarantine) => quarantine,
        Err(error) => {
            eprintln!("quarantine: {error:#}");
            return ExitCode::from(2);
        }
    };
    if quarantine.entries.len() > MAX_ENTRIES {
        eprintln!(
            "quarantine: {QUARANTINE_FILE} holds {} entries; at most {MAX_ENTRIES} are allowed",
            quarantine.entries.len()
        );
        return ExitCode::from(1);
    }
    println!("{}", filterset(&quarantine.entries));
    ExitCode::SUCCESS
}

fn load() -> Result<Quarantine> {
    let source =
        fs::read_to_string(QUARANTINE_FILE).with_context(|| format!("read {QUARANTINE_FILE}"))?;
    serde_json::from_str(&source).with_context(|| format!("parse {QUARANTINE_FILE}"))
}

fn filterset(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return "all()".to_owned();
    }
    let tests: Vec<String> = entries
        .iter()
        .map(|entry| format!("test(={})", entry.test_id))
        .collect();
    format!("not ({})", tests.join(" | "))
}
