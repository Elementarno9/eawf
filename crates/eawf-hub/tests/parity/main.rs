//! L4 parity: replays the recorded 0.7.4 corpus against the hub and writes
//! the comparator report the gate lane uploads.
//!
//! Until the hub answers an operation, every exchange is classed
//! `not_served` and no difference is recorded; the normaliser, the mapping
//! of merged operations and the field comparison replace that classing once
//! the hub serves reads.
//!
//! `EAWF_PARITY_CORPUS` names a corpus folder laid out as
//! `corpus/<recording>/index.jsonl` plus records (default: the scrubbed
//! subset under `tests/parity/fixtures/`), `EAWF_PARITY_RECORDING` picks the
//! recording (default: the lexically greatest `<date>-<n>`) and
//! `EAWF_PARITY_REPORT` the report file (default: `parity/report.json` in
//! the target folder).

mod corpus;
mod replay;
mod report;
mod sha256;

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use crate::corpus::CorpusError;
use crate::replay::{Replay, ReplayError};
use crate::report::{ExchangeClass, Report};

#[test]
fn parity_replay_not_served_classes_every_exchange_of_the_named_corpus() -> Result<()> {
    let replay = Replay::from_env(|name| std::env::var_os(name))?;
    let report = replay.run()?;

    let rows = index_rows(&replay.recording)?;
    ensure!(rows > 0, "the replayed recording holds no exchange");
    assert_eq!(report.exchanges.len(), rows);
    assert_eq!(report.totals.not_served, u64::try_from(rows)?);
    assert_eq!(report.totals.equal + report.totals.intended, 0);
    assert_eq!(report.totals.unexplained, 0);
    assert_eq!(report.unexplained_differences, 0);
    for exchange in &report.exchanges {
        assert_eq!(
            exchange.class,
            ExchangeClass::NotServed,
            "{}",
            exchange.exchange
        );
        assert!(exchange.differences.is_empty(), "{}", exchange.exchange);
    }
    ensure!(
        replay.report.is_file(),
        "no report at {}",
        replay.report.display()
    );
    Ok(())
}

#[test]
fn parity_replay_not_served_replays_the_committed_subset_by_default() -> Result<()> {
    let scratch = Scratch::new("committed")?;
    let replay = Replay::from_env(lookup(&[(
        "EAWF_PARITY_REPORT",
        &scratch.0.join("report.json"),
    )]))?;
    assert_eq!(replay.corpus, replay::committed_corpus());

    let report = replay.run()?;
    let rows = index_rows(&replay.recording)?;
    ensure!(
        (1..=20).contains(&rows),
        "the committed subset holds {rows} exchanges"
    );
    assert_eq!(report.totals.not_served, u64::try_from(rows)?);
    assert_eq!(report.unexplained_differences, 0);
    Ok(())
}

#[test]
fn parity_corpus_refuses_record_format_2() -> Result<()> {
    let scratch = Scratch::with_committed_corpus("format-2")?;
    let recording = scratch.recording("2026-12-10-7");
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
    let recording = scratch.recording("2026-12-10-7");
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
    let recording = scratch.recording("2026-12-10-7");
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
    let record = scratch.recording("2026-12-10-7").join("F2/X068.json");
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
    let recording = scratch.recording("2026-12-10-7");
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
    for exchange in raw["exchanges"].as_array().context("exchanges is a list")? {
        assert_eq!(
            keys(exchange)?,
            BTreeSet::from([
                "class",
                "differences",
                "exchange",
                "operation",
                "rust_operation"
            ])
        );
        assert_eq!(exchange["class"], "not_served");
    }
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
    assert_eq!(replay.recording, scratch.recording("2026-12-10-8"));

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
        ("EAWF_PARITY_RECORDING", Path::new("2026-12-10-7")),
        ("EAWF_PARITY_REPORT", &scratch.0.join("report.json")),
    ]))?;
    assert_eq!(replay.recording, scratch.recording("2026-12-10-7"));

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
        matches!(refused, Err(CorpusError::NoRecording { .. })),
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
    let older = scratch.recording("2026-12-10-7");
    let newer = scratch.recording("2026-12-10-8");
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
    let replay = Replay::from_env(lookup(&[
        ("EAWF_PARITY_CORPUS", &scratch.0),
        ("EAWF_PARITY_REPORT", &report),
    ]))?;
    match replay.run() {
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
