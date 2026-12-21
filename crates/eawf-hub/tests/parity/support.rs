//! The helpers the parity tests share across the parity and end-to-end
//! targets: scratch corpora, edits of their files, refused replays and
//! the consistency check of a report.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde_json::Value;

use super::cli::Eawf;
use super::corpus::CorpusError;
use super::replay::{self, Replay, ReplayError};
use super::report::{DifferenceClass, ExchangeClass, Report};
use super::sha256;

/// The recording the committed subset holds.
pub const RECORDING: &str = "2026-12-10-7";

/// Checks that the report's totals and count of unexplained differences
/// agree with its rows, and each row's class with its differences.
pub fn assert_adds_up(report: &Report) {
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

/// The corpus errors as the error of a test.
pub fn corpus_errors(errors: Vec<CorpusError>) -> anyhow::Error {
    ReplayError::Corpus(errors).into()
}

/// The replay of `scratch`'s corpus, writing its report into it.
pub fn replay_of(scratch: &Scratch) -> Result<Replay> {
    Ok(Replay::from_env(lookup(&[
        ("EAWF_PARITY_CORPUS", &scratch.0),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?)
}

/// Edits the mapping entries of `scratch`'s corpus.
pub fn rewrite_mapping(scratch: &Scratch, edit: impl FnOnce(&mut Vec<Value>)) -> Result<()> {
    let path = scratch.0.join("mapping.json");
    let mut entries: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path)?)?;
    edit(&mut entries);
    fs::write(path, serde_json::to_vec_pretty(&entries)?)?;
    Ok(())
}

/// A folder under the target's test scratch root, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// Creates an empty folder named after `name` and this process, so
    /// tests running side by side never share one.
    pub fn new(name: &str) -> Result<Self> {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("parity-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Creates a folder holding a copy of the committed corpus.
    pub fn with_committed_corpus(name: &str) -> Result<Self> {
        let scratch = Self::new(name)?;
        copy_tree(&replay::committed_corpus(), &scratch.0)?;
        Ok(scratch)
    }

    /// The folder of the recording `name` in this corpus.
    pub fn recording(&self, name: &str) -> PathBuf {
        self.0.join("corpus").join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs the replay of `scratch`, its CLI reads through `eawf` when given,
/// and returns the corpus errors it refused with, after checking that no
/// report was written.
pub fn refused(scratch: &Scratch, eawf: Option<&'static Eawf>) -> Result<Vec<CorpusError>> {
    let report = scratch.0.join("report.json");
    match replay_of(scratch)?.run(eawf) {
        Err(ReplayError::Corpus(errors)) => {
            ensure!(!report.exists(), "a refused corpus still wrote a report");
            Ok(errors)
        }
        Err(other) => Err(other.into()),
        Ok(_) => anyhow::bail!("the damaged corpus replayed"),
    }
}

/// An environment of the variables in `pairs` only.
pub fn lookup(pairs: &[(&str, &Path)]) -> impl Fn(&str) -> Option<OsString> {
    let vars: HashMap<String, OsString> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.as_os_str().to_owned()))
        .collect();
    move |name| vars.get(name).cloned()
}

/// Edits the record at `path` of `recording` and rewrites its index row's
/// digest, so the edit reaches the record checks rather than the digest
/// check.
pub fn rewrite_record(recording: &Path, path: &str, edit: impl FnOnce(&mut Value)) -> Result<()> {
    let file = recording.join(path);
    let mut record: Value = serde_json::from_str(&fs::read_to_string(&file)?)?;
    edit(&mut record);
    let bytes = serde_json::to_vec_pretty(&record)?;
    fs::write(&file, &bytes)?;
    let digest = sha256::digest(&bytes);
    rewrite_index_row(recording, path, |row| row["sha256"] = Value::from(digest))
}

/// Edits the index row of `recording` whose `path` is `path`.
pub fn rewrite_index_row(
    recording: &Path,
    path: &str,
    edit: impl FnOnce(&mut Value),
) -> Result<()> {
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

/// Copies the folder `from` into `to`, recursively.
pub fn copy_tree(from: &Path, to: &Path) -> Result<()> {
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
