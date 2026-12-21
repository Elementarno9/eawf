//! The closed 0.7.4 readers over the scrubbed fixture trees: every source
//! parses with no refused row and the rows read per file equal its line
//! count; unknown fields and duplicate keys are refused naming file and
//! line; the release stores read whole; the generation resolves or stops
//! with its code; the rewrite map translates recorded hashes only.
//!
//! Each test unpacks its archive into a temporary folder and edits only
//! that copy, so the fixtures folder is never written.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use eawf_layout::{Class, Env, Repo};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_store::import::legacy::{
    ArtifactPayload, AuditPayload, CalibrationPayload, CommitRef, DecisionPayload, LegacyError,
    LegacyTree, MilestonePayload, RowDefect, StateProject, StateTask, TaskPayload, marker_path,
    read_tree, selection_path,
};
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/legacy");

/// The four fixture trees.
const TREES: [&str; 4] = ["F2", "F4", "F5", "F5-phases"];

/// The line counts of every file the reader reads, per tree, as the
/// fixtures' manifest lists them; `<gen>` stands for the generation folder.
fn expected_counts(tree: &str) -> BTreeMap<String, usize> {
    let generation = |rel: &str| format!(".ea/generations/<gen>/{rel}");
    let store = |name: &str| format!(".ea/store/{name}.jsonl");
    let mut counts = BTreeMap::new();
    match tree {
        "F2" => {
            counts.insert(generation("history/change.jsonl"), 35);
            counts.insert(generation("ledger/batch.jsonl"), 1);
            counts.insert(generation("ledger/milestone.jsonl"), 2);
            counts.insert(generation("ledger/task.jsonl"), 3);
            counts.insert(generation("local/history/change.jsonl"), 11);
            counts.insert(generation("local/ledger/run.jsonl"), 8);
            counts.insert(store("event"), 51);
        }
        "F4" => {
            counts.insert(generation("history/change.jsonl"), 9);
            counts.insert(generation("ledger/decision.jsonl"), 1);
            counts.insert(generation("ledger/evidence.jsonl"), 1);
            counts.insert(generation("local/history/change.jsonl"), 4);
            counts.insert(generation("local/ledger/run.jsonl"), 2);
            counts.insert(store("event"), 18);
        }
        _ => {
            for (ledger, rows) in [
                ("actual", 13),
                ("artifact", 8),
                ("audit", 5),
                ("batch", 22),
                ("campaign_finding", 42),
                ("decision", 59),
                ("estimate", 4),
                ("evidence", 8),
                ("incident", 21),
                ("legacy", 4),
                ("memory", 53),
                ("milestone", if tree == "F5" { 15 } else { 17 }),
                ("receipt", 39),
                ("run", 712),
                ("task", 53),
            ] {
                counts.insert(generation(&format!("ledger/{ledger}.jsonl")), rows);
            }
            counts.insert(
                generation(
                    "ledger/snapshots/task.7c08963659bc2accbf613a117725a7293bde916deae06468e62305c79c603e25.jsonl",
                ),
                52,
            );
            counts.insert(generation("history/change.jsonl"), 120);
            counts.insert(store("conformance_stage"), 84);
            counts.insert(store("release"), 43);
            counts.insert(store("release_checkpoint_receipt"), 250);
            counts.insert(store("release_record"), 87);
            counts.insert(store("release_train_advance"), 3);
        }
    }
    counts
}

/// The generation id of each tree, from the fixtures' manifest.
fn expected_generation(tree: &str) -> &'static str {
    match tree {
        "F2" => "gen-5b0ad9062b04c597",
        "F4" => "gen-adce8c75de2133c9",
        _ => "gen-ca819f3245bf71a8",
    }
}

/// A fixture tree unpacked into its own temporary folder.
struct Tree {
    root: PathBuf,
    _dir: TempDir,
}

impl Tree {
    fn unpack(name: &str) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
        tar::Archive::new(flate2::read::GzDecoder::new(archive)).unpack(dir.path())?;
        Ok(Self {
            root: dir.path().to_path_buf(),
            _dir: dir,
        })
    }

    /// Classes the tree through discovery, as the importer does, and reads
    /// it.
    fn read(&self) -> Result<Result<LegacyTree, LegacyError>, Box<dyn Error>> {
        let env: Env = [("EAWF_ROOT", self.root.clone().into_os_string())]
            .into_iter()
            .collect();
        let repo = Repo::discover(&self.root, &env)?;
        Ok(read_tree(&repo))
    }

    fn generation_file(&self, rel: &str) -> PathBuf {
        let generation = fs::read_dir(self.root.join(".ea").join("generations"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("gen-"))
            })
            .unwrap_or_default();
        generation.join(rel)
    }

    /// Replaces the first match of `from` on line `line` (from 1) of `file`.
    fn edit_line(&self, file: &Path, line: usize, from: &str, to: &str) -> TestResult {
        let text = fs::read_to_string(file)?;
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let target = &mut lines[line - 1];
        assert!(target.contains(from), "line {line} holds {from}");
        *target = target.replacen(from, to, 1);
        fs::write(file, lines.join("\n") + "\n")?;
        Ok(())
    }

    /// Rewrites the JSON document `rel` (relative to the root) by `change`.
    fn edit_document(&self, rel: &Path, change: impl FnOnce(&mut Value)) -> TestResult {
        let path = self.root.join(rel);
        let mut document: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        change(&mut document);
        fs::write(&path, serde_json::to_string_pretty(&document)? + "\n")?;
        Ok(())
    }

    /// Rewrites the generation document by `change`.
    fn edit_generation_document(&self, change: impl FnOnce(&mut Value)) -> TestResult {
        let path = self.generation_file("state.json");
        self.edit_document(path.strip_prefix(&self.root)?, change)
    }

    /// Rewrites line `line` (from 1) of the generation file `rel` by
    /// `change`, keeping it one line.
    fn edit_row(&self, rel: &str, line: usize, change: impl FnOnce(&mut Value)) -> TestResult {
        let path = self.generation_file(rel);
        let text = fs::read_to_string(&path)?;
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut row: Value = serde_json::from_str(&lines[line - 1])?;
        change(&mut row);
        lines[line - 1] = serde_json::to_string(&row)?;
        fs::write(&path, lines.join("\n") + "\n")?;
        Ok(())
    }
}

/// The rows read per file, keyed like [`expected_counts`].
fn read_counts(tree: &LegacyTree) -> BTreeMap<String, usize> {
    let generation = &tree.generation.id;
    let key = |path: &Path| {
        let text: Vec<String> = path
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        text.join("/").replace(generation.as_str(), "<gen>")
    };
    let mut counts = BTreeMap::new();
    macro_rules! sources {
        ($($sources:expr),* $(,)?) => {
            $(for source in $sources {
                counts.insert(key(&source.path), source.rows.len());
            })*
        };
    }
    let ledgers = &tree.ledgers;
    sources!(
        &ledgers.actual.sources,
        &ledgers.artifact.sources,
        &ledgers.audit.sources,
        &ledgers.batch.sources,
        &ledgers.campaign_finding.sources,
        &ledgers.decision.sources,
        &ledgers.estimate.sources,
        &ledgers.evidence.sources,
        &ledgers.incident.sources,
        &ledgers.legacy.sources,
        &ledgers.memory.sources,
        &ledgers.milestone.sources,
        &ledgers.receipt.sources,
        &ledgers.task.sources,
        &tree.history,
        &tree.releases.record,
        &tree.releases.checkpoint_receipt,
        &tree.releases.release,
        &tree.releases.conformance_stage,
        &tree.releases.train_advance,
        &tree.rewrite_pairs,
    );
    for counted in ledgers.run.iter().chain(&tree.releases.event) {
        counts.insert(key(&counted.path), counted.rows);
    }
    counts
}

fn newlines(path: &Path) -> Result<usize, Box<dyn Error>> {
    Ok(fs::read(path)?
        .iter()
        .filter(|byte| **byte == b'\n')
        .count())
}

#[test]
fn legacy_read_every_row_of_each_tree_parses_closed_with_counts_matching_the_files() -> TestResult {
    for name in TREES {
        let tree = Tree::unpack(name)?;
        let read = tree.read()??;
        let counts = read_counts(&read);
        assert_eq!(counts, expected_counts(name), "{name}");
        for (rel, rows) in &counts {
            let path = tree.root.join(rel.replace("<gen>", &read.generation.id));
            assert_eq!(newlines(&path)?, *rows, "{name} {rel}");
        }
    }
    Ok(())
}

#[test]
fn legacy_read_task_ledger_holds_all_19_shapes_of_the_live_file() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let read = tree.read()??;
    let live = read
        .ledgers
        .task
        .sources
        .iter()
        .find(|source| source.path.ends_with("ledger/task.jsonl"))
        .ok_or("no live task ledger")?;
    let mut shapes = BTreeSet::new();
    for row in &live.rows {
        let shape = match &row.payload {
            TaskPayload::Task(task) => format!(
                "task {} {:?}",
                row.status,
                [
                    task.claimed_by.is_some(),
                    task.depends_on.is_some(),
                    task.description.is_some(),
                    task.effort.is_some(),
                    task.exclusive.is_some(),
                    task.first_claimed_at.is_some(),
                    task.role.is_some(),
                    task.title.is_some(),
                    task.write_claims.is_some(),
                ]
            ),
            TaskPayload::LegacyContinued(_) => format!("continued {}", row.status),
            TaskPayload::Release(_) | TaskPayload::Legacy(_) => format!("other {}", row.status),
        };
        shapes.insert(shape);
    }
    assert_eq!(shapes.len(), 19, "{shapes:#?}");
    Ok(())
}

#[test]
fn legacy_read_imported_decisions_parse_through_their_legacy_arm() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let read = tree.read()??;
    let rows: Vec<_> = read
        .ledgers
        .decision
        .sources
        .iter()
        .flat_map(|source| &source.rows)
        .collect();
    let legacy: Vec<_> = rows
        .iter()
        .filter_map(|row| match &row.payload {
            DecisionPayload::Legacy(imported) => Some((row.status.as_str(), imported)),
            DecisionPayload::Decision(_) => None,
        })
        .collect();
    assert_eq!(rows.len(), 59);
    assert_eq!(legacy.len(), 21);
    assert!(legacy.iter().all(|(status, _)| *status == "imported"));
    let carried: BTreeSet<&str> = legacy
        .iter()
        .map(|(_, imported)| imported.payload.status.as_str())
        .collect();
    assert_eq!(carried, BTreeSet::from(["active", "superseded"]));
    Ok(())
}

#[test]
fn legacy_read_legacy_phases_parse_as_milestone_rows() -> TestResult {
    for (name, phases) in [
        ("F5", vec!["P21"]),
        ("F5-phases", vec!["P00", "P21", "P36"]),
    ] {
        let tree = Tree::unpack(name)?;
        let read = tree.read()??;
        let legacy: BTreeSet<&str> = read
            .ledgers
            .milestone
            .sources
            .iter()
            .flat_map(|source| &source.rows)
            .filter(|row| matches!(row.payload, MilestonePayload::Legacy(_)))
            .map(|row| row.record_key.as_str())
            .collect();
        assert_eq!(legacy, phases.into_iter().collect(), "{name}");
    }
    Ok(())
}

#[test]
fn legacy_read_generation_document_mixes_enveloped_and_bare_tasks() -> TestResult {
    for (name, enveloped, bare, titled, code, project) in [
        ("F2", 0, 4, 0, "PRFB", "PRFB"),
        ("F4", 0, 1, 0, "PRFD", "PRFD"),
        ("F5", 4, 6, 3, "EAWF", "E\u{e4} Workflow"),
    ] {
        let tree = Tree::unpack(name)?;
        let read = tree.read()??;
        let tasks = read.document.task.values();
        let count =
            |wanted: fn(&StateTask) -> bool| tasks.clone().filter(|task| wanted(task)).count();
        assert_eq!(
            count(|task| matches!(task, StateTask::Enveloped(_))),
            enveloped,
            "{name}"
        );
        assert_eq!(
            count(|task| matches!(task, StateTask::Bare(_))),
            bare,
            "{name}"
        );
        assert_eq!(
            count(|task| matches!(task, StateTask::Bare(row) if row.title.is_some())),
            titled,
            "{name}"
        );
        assert_eq!(read.project.code, code);
        assert_eq!(read.project.name, project);
    }
    let read = Tree::unpack("F5")?.read()??;
    assert!(
        read.document
            .project
            .values()
            .all(|row| matches!(row, StateProject::Enveloped(_)))
    );
    Ok(())
}

#[test]
fn legacy_read_refuses_an_unknown_field_naming_file_and_line() -> TestResult {
    for (line, from, to) in [
        (
            2,
            r#""payload":{"uid":"#,
            r#""payload":{"extra_field":1,"uid":"#,
        ),
        (
            3,
            r#"{"schema_version""#,
            r#"{"extra_field":1,"schema_version""#,
        ),
    ] {
        let tree = Tree::unpack("F2")?;
        let ledger = tree.generation_file("ledger/task.jsonl");
        tree.edit_line(&ledger, line, from, to)?;
        let error = tree.read()?.err().ok_or("an unknown field was read")?;
        assert!(
            matches!(
                &error,
                LegacyError::Row { file, line: refused, defect: RowDefect::Shape { .. } }
                    if tree.root.join(file) == ledger && *refused == line
            ),
            "{error:?}"
        );
    }
    Ok(())
}

#[test]
fn legacy_read_refuses_a_duplicate_key_instead_of_keeping_the_last() -> TestResult {
    for (from, to, key) in [
        (
            r#""record_key":"PRFB-0003""#,
            r#""record_key":"PRFB-0003","record_key":"PRFB-0099""#,
            "record_key",
        ),
        (
            r#""origin":{"kind":"native""#,
            r#""origin":{"kind":"native","kind":"imported""#,
            "kind",
        ),
    ] {
        let tree = Tree::unpack("F2")?;
        let ledger = tree.generation_file("ledger/task.jsonl");
        tree.edit_line(&ledger, 2, from, to)?;
        let error = tree.read()?.err().ok_or("a duplicate key was read")?;
        assert_eq!(
            error,
            LegacyError::Row {
                file: ledger.strip_prefix(&tree.root)?.to_path_buf(),
                line: 2,
                defect: RowDefect::DuplicateKey {
                    key: key.to_owned()
                },
            }
        );
    }
    Ok(())
}

#[test]
fn legacy_read_boundaries_empty_ledger_torn_tail_unknown_ledger_and_class() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let empty = tree.generation_file("ledger/evidence.jsonl");
    fs::write(&empty, "")?;
    let read = tree.read()??;
    assert_eq!(read.ledgers.evidence.sources.len(), 1);
    assert!(read.ledgers.evidence.sources[0].rows.is_empty());

    let ledger = tree.generation_file("ledger/task.jsonl");
    let text = fs::read_to_string(&ledger)?;
    fs::write(&ledger, text.trim_end_matches('\n'))?;
    assert!(matches!(
        tree.read()?,
        Err(LegacyError::Row {
            line: 3,
            defect: RowDefect::Unterminated,
            ..
        })
    ));
    fs::write(&ledger, text)?;

    let unknown = tree.generation_file("ledger/unknown_kind.jsonl");
    fs::write(&unknown, "")?;
    assert_eq!(
        tree.read()?,
        Err(LegacyError::UnknownLedger {
            file: unknown.strip_prefix(&tree.root)?.to_path_buf()
        })
    );

    let managed = tempfile::tempdir()?;
    fs::create_dir_all(managed.path().join(".ea").join("state"))?;
    let repo = Repo {
        main_root: managed.path().to_path_buf(),
        class: Class::Managed,
    };
    let error = read_tree(&repo).err().ok_or("a managed tree was read")?;
    assert_eq!(error.code(), ErrorCode::UsageError);
    assert!(matches!(
        error,
        LegacyError::NotLegacy {
            class: Class::Managed,
            ..
        }
    ));
    Ok(())
}

#[test]
fn legacy_release_store_reads_every_row_with_zero_rejections() -> TestResult {
    for name in TREES {
        let tree = Tree::unpack(name)?;
        let read = tree.read()??;
        let stores = &read.releases;
        let rows = [
            stores
                .record
                .as_ref()
                .map(|source| (&source.path, source.rows.len())),
            stores
                .checkpoint_receipt
                .as_ref()
                .map(|source| (&source.path, source.rows.len())),
            stores
                .release
                .as_ref()
                .map(|source| (&source.path, source.rows.len())),
            stores
                .conformance_stage
                .as_ref()
                .map(|source| (&source.path, source.rows.len())),
            stores
                .train_advance
                .as_ref()
                .map(|source| (&source.path, source.rows.len())),
        ];
        if name.starts_with("F5") {
            let counts: Vec<usize> = rows.iter().flatten().map(|(_, rows)| *rows).collect();
            assert_eq!(counts, [87, 250, 43, 84, 3], "{name}");
            for (rel, read_rows) in rows.iter().flatten() {
                assert_eq!(newlines(&tree.root.join(rel))?, *read_rows, "{name}");
            }
            assert_eq!(stores.event, None);
        } else {
            assert!(rows.iter().all(Option::is_none), "{name}");
            let event = stores.event.as_ref().ok_or("no event store")?;
            assert_eq!(event.rows, if name == "F2" { 51 } else { 18 });
        }
    }
    Ok(())
}

#[test]
fn legacy_release_store_gate_names_stay_plain_strings() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let read = tree.read()??;
    let source = read
        .releases
        .checkpoint_receipt
        .as_ref()
        .ok_or("no checkpoint receipts")?;
    let gates: BTreeSet<&str> = source
        .rows
        .iter()
        .map(|row| row.payload.gate.as_str())
        .collect();
    let raw: BTreeSet<String> = fs::read_to_string(tree.root.join(&source.path))?
        .lines()
        .map(|line| -> Result<String, Box<dyn Error>> {
            let row: Value = serde_json::from_str(line)?;
            Ok(row["payload"]["gate"]
                .as_str()
                .ok_or("gate is a string")?
                .to_owned())
        })
        .collect::<Result<_, _>>()?;
    assert_eq!(gates, raw.iter().map(String::as_str).collect());
    assert_eq!(gates.len(), 26);
    Ok(())
}

#[test]
fn legacy_release_store_reads_records_without_the_authority_field() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let path = tree
        .root
        .join(".ea")
        .join("store")
        .join("release_record.jsonl");
    let mut stripped = String::new();
    for line in fs::read_to_string(&path)?.lines() {
        let mut row: Value = serde_json::from_str(line)?;
        let payload = row["payload"]
            .as_object_mut()
            .ok_or("payload is an object")?;
        let before = payload.len();
        payload.retain(|field, _| !field.starts_with("authority_"));
        assert_eq!(payload.len(), before - 1);
        stripped.push_str(&serde_json::to_string(&row)?);
        stripped.push('\n');
    }
    fs::write(&path, stripped)?;
    let read = tree.read()??;
    let record = read.releases.record.as_ref().ok_or("no release records")?;
    assert_eq!(record.rows.len(), 87);
    Ok(())
}

#[test]
fn legacy_release_store_refuses_an_unknown_field_naming_file_and_line() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let path = tree
        .root
        .join(".ea")
        .join("store")
        .join("release_checkpoint_receipt.jsonl");
    tree.edit_line(&path, 250, r#""gate":"#, r#""gate_name":"x","gate":"#)?;
    let error = tree.read()?.err().ok_or("an unknown field was read")?;
    assert!(
        matches!(&error, LegacyError::Row { file, line: 250, defect: RowDefect::Shape { .. } }
            if tree.root.join(file) == path),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn legacy_generation_resolves_from_the_marker_and_selection() -> TestResult {
    for name in TREES {
        let read = Tree::unpack(name)?.read()??;
        let id = expected_generation(name);
        assert_eq!(read.generation.id, id);
        assert_eq!(
            read.generation.dir,
            Path::new(".ea").join("generations").join(id)
        );
        assert_eq!(read.generation.marker.generation_id, id);
        assert_eq!(read.generation.selection.generation_id, id);
    }
    Ok(())
}

#[test]
fn legacy_generation_marker_naming_another_generation_stops_with_exit_5() -> TestResult {
    let tree = Tree::unpack("F4")?;
    tree.edit_document(&marker_path(), |marker| {
        marker["generation_id"] = Value::from("gen-0000000000000000");
    })?;
    let error = tree.read()?.err().ok_or("a mismatched marker was read")?;
    assert_eq!(
        error,
        LegacyError::GenerationMismatch {
            marker: "gen-0000000000000000".to_owned(),
            selected: "gen-adce8c75de2133c9".to_owned(),
        }
    );
    assert_eq!(error.code(), ErrorCode::GenerationMismatch);
    assert_eq!(error.code().exit(), Some(ExitCode::InternalError));
    assert_eq!(error.code().exit().map(ExitCode::code), Some(5));
    assert!(error.to_string().starts_with("generation_mismatch:"));
    Ok(())
}

#[test]
fn legacy_generation_changed_selected_digest_is_refused() -> TestResult {
    let digest = "adce8c75de2133c9e6fb14958fe03ba816262037c6ee7468296b0a81bf2a3727";
    let mut last = digest.to_owned();
    last.replace_range(63.., "8");
    let mut first = digest.to_owned();
    first.replace_range(..1, "b");
    for changed in [last, first, digest[..63].to_owned()] {
        let tree = Tree::unpack("F4")?;
        tree.edit_document(&selection_path(), |selection| {
            selection["manifest_digest"] = Value::from(changed.clone());
        })?;
        let error = tree.read()?.err().ok_or("a changed digest was read")?;
        assert_eq!(
            error,
            LegacyError::SelectedDigest {
                generation: "gen-adce8c75de2133c9".to_owned(),
                digest: changed,
                pinned: digest.to_owned(),
            }
        );
        assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
    }
    let tree = Tree::unpack("F4")?;
    fs::remove_file(tree.root.join(selection_path()))?;
    assert_eq!(
        tree.read()?,
        Err(LegacyError::Missing {
            file: selection_path()
        })
    );
    Ok(())
}

#[test]
fn legacy_generation_rewrite_map_translates_recorded_hashes_only() -> TestResult {
    let recorded = "44fa5012a1d32a1f3dccfcc3beb563870a25df3d";
    let between = "1111111111111111111111111111111111111111";
    let rewritten = "2222222222222222222222222222222222222222";
    let unmapped = "3333333333333333333333333333333333333333";
    let tree = Tree::unpack("F2")?;
    let map = tree
        .root
        .join(".ea")
        .join("store")
        .join("rewrite_map.jsonl");
    let pair = |old: &str, new: &str| {
        format!(r#"{{"old":"{old}","new":"{new}","applied_at":"2026-12-20T00:00:00Z"}}"#)
    };
    fs::write(
        &map,
        format!(
            "{}\n{}\n",
            pair(recorded, between),
            pair(between, rewritten)
        ),
    )?;
    let read = tree.read()??;
    assert_eq!(
        read.rewrite_pairs.as_ref().map(|source| source.rows.len()),
        Some(2)
    );
    assert_eq!(
        read.rewrite_map.translate(recorded),
        CommitRef::Rewritten {
            old: recorded.to_owned(),
            new: rewritten.to_owned(),
        }
    );
    assert_eq!(
        read.rewrite_map.translate(unmapped),
        CommitRef::Legacy(unmapped.to_owned())
    );

    let without = Tree::unpack("F2")?.read()??;
    assert_eq!(without.rewrite_pairs, None);
    assert_eq!(
        without.rewrite_map.translate(recorded),
        CommitRef::Legacy(recorded.to_owned())
    );

    fs::write(
        &map,
        format!("{}\n{}\n", pair(recorded, between), pair(between, recorded)),
    )?;
    assert!(matches!(
        tree.read()?,
        Err(LegacyError::RewriteCycle { .. })
    ));
    Ok(())
}

#[test]
fn legacy_read_plan_revision_without_a_provider_tuple() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_generation_document(|document| {
        if let Some(plan) = document["plan_revision"]["PRV-0331"].as_object_mut() {
            plan.remove("provider_tuple");
        }
    })?;
    let read = tree.read()??;
    let plans = &read.document.plan_revision;
    assert_eq!(plans.len(), 4);
    assert_eq!(plans["PRV-0331"].provider_tuple, None);
    assert!(plans["PRV-0332"].provider_tuple.is_some());
    Ok(())
}

#[test]
fn legacy_read_calibration_rows_with_no_task_and_nulled_fields() -> TestResult {
    let tree = Tree::unpack("F5")?;
    for ledger in ["ledger/actual.jsonl", "ledger/estimate.jsonl"] {
        tree.edit_row(ledger, 1, |row| {
            row["payload"]["task_ref"] = Value::Null;
            row["payload"]["nulled_fields"] = serde_json::json!(["cost_usd", "tokens"]);
        })?;
    }
    let read = tree.read()??;
    for (ledger, rows) in [(&read.ledgers.actual, 13), (&read.ledgers.estimate, 4)] {
        let source = &ledger.sources[0];
        assert_eq!(source.rows.len(), rows);
        let CalibrationPayload::Legacy(first) = &source.rows[0].payload;
        assert_eq!(first.task_ref, None);
        assert_eq!(
            first.nulled_fields.as_deref(),
            Some(["cost_usd".to_owned(), "tokens".to_owned()].as_slice())
        );
        let CalibrationPayload::Legacy(second) = &source.rows[1].payload;
        assert!(second.task_ref.is_some());
        assert_eq!(second.nulled_fields, None);
    }
    Ok(())
}

#[test]
fn legacy_read_artifact_without_a_size_and_audit_without_a_report() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_row("ledger/artifact.jsonl", 2, |row| {
        row["payload"]["payload"]["size_bytes"] = Value::Null;
    })?;
    tree.edit_row("ledger/audit.jsonl", 2, |row| {
        row["payload"]["payload"]["report_artifact_id"] = Value::Null;
    })?;
    let read = tree.read()??;
    let artifact = &read.ledgers.artifact.sources[0].rows[1].payload;
    assert!(
        matches!(artifact, ArtifactPayload::Artifact(wrapped) if wrapped.payload.size_bytes.is_none()),
        "{artifact:?}"
    );
    let audit = &read.ledgers.audit.sources[0].rows[1].payload;
    assert!(
        matches!(audit, AuditPayload::Audit(wrapped) if wrapped.payload.report_artifact_id.is_none()),
        "{audit:?}"
    );
    Ok(())
}

#[test]
fn legacy_read_planned_batch_without_a_target_branch() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_generation_document(|document| {
        document["batch"]["BAT-0201"]["target_branch"] = Value::Null;
    })?;
    let read = tree.read()??;
    assert_eq!(read.document.batch["BAT-0201"].target_branch, None);
    assert_eq!(
        read.document.batch["BAT-0202"].target_branch.as_deref(),
        Some("main")
    );
    Ok(())
}

#[test]
fn legacy_read_carried_over_project_row_without_track_ids() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_generation_document(|document| {
        if let Some(row) = document["project"]["EAWF"]["payload"]["payload"].as_object_mut() {
            row.remove("track_ids");
        }
    })?;
    let read = tree.read()??;
    assert_eq!(read.project.code, "EAWF");
    assert!(matches!(
        &read.document.project["EAWF"],
        StateProject::Enveloped(envelope) if envelope.payload.payload.track_ids.is_none()
    ));
    Ok(())
}

#[test]
fn legacy_read_track_outcomes_of_the_generation_document() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_generation_document(|document| {
        document["track_outcome"] = serde_json::json!({
            "G01": {
                "payload": {
                    "origin": {"kind": "legacy", "source_id": "G01"},
                    "payload": {"id": "G01", "status": "open", "title": "Ship the widget"},
                    "payload_digest": "sha256:0000",
                    "record_key": "G01",
                    "source_collection": "goals",
                    "target": "track_outcome",
                    "urn": null
                },
                "recorded_at": "2026-10-01T00:00:00Z",
                "status": "imported"
            }
        });
    })?;
    let read = tree.read()??;
    let outcomes = &read.document.track_outcome;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes["G01"].payload.source_collection, "goals");
    assert!(
        Tree::unpack("F2")?
            .read()??
            .document
            .track_outcome
            .is_empty()
    );

    tree.edit_generation_document(|document| {
        document["track_outcome"]["G01"]["note"] = Value::from("x");
    })?;
    assert!(matches!(tree.read()?, Err(LegacyError::Document { .. })));
    Ok(())
}

#[test]
fn legacy_read_enveloped_task_with_a_continuation() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let continuation = serde_json::json!([{
        "actor": "OPERATOR",
        "at": "2026-10-01T00:00:00Z",
        "evidence_refs": [],
        "from_status": "DRAFT",
        "gate_receipts": [],
        "reason": "Replaced by a later Task",
        "to_status": "DROPPED"
    }]);
    tree.edit_generation_document(|document| {
        document["task"]["B029"]["continuation"] = continuation.clone();
    })?;
    let read = tree.read()??;
    let tasks = &read.document.task;
    assert!(
        matches!(&tasks["B029"], StateTask::Continued(task)
            if task.continuation == continuation && task.status == "DROPPED"),
        "{:?}",
        tasks["B029"]
    );
    assert!(matches!(&tasks["B047"], StateTask::Enveloped(_)));
    Ok(())
}

#[test]
fn legacy_read_document_without_a_project_row_names_the_repository() -> TestResult {
    let remove_project = |document: &mut Value| {
        if let Some(document) = document.as_object_mut() {
            document.remove("project");
        }
    };
    let tree = Tree::unpack("F4")?;
    tree.edit_generation_document(remove_project)?;
    let read = tree.read()??;
    assert!(read.document.project.is_empty());
    assert_eq!(read.project.code, "PRFD");
    assert_eq!(read.project.name, "PRFD");

    tree.edit_generation_document(|document| {
        document["repository"] = serde_json::json!({});
    })?;
    let error = tree
        .read()?
        .err()
        .ok_or("a document naming no project was read")?;
    assert!(matches!(error, LegacyError::ProjectRows { found: 0, .. }));
    assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);

    let two_repositories = Tree::unpack("F2")?;
    two_repositories.edit_generation_document(remove_project)?;
    assert!(matches!(
        two_repositories.read()?,
        Err(LegacyError::ProjectRows { found: 0, .. })
    ));
    Ok(())
}

#[test]
fn legacy_read_artifact_without_a_digest() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.edit_row("ledger/artifact.jsonl", 2, |row| {
        if let Some(artifact) = row["payload"]["payload"].as_object_mut() {
            artifact.remove("sha256");
        }
    })?;
    let read = tree.read()??;
    let artifact = &read.ledgers.artifact.sources[0].rows[1].payload;
    assert!(
        matches!(artifact, ArtifactPayload::Artifact(wrapped) if wrapped.payload.sha256.is_none()),
        "{artifact:?}"
    );
    Ok(())
}

/// The PRFB-0001 entry of F2's status projection, as the projection
/// `projection` holds it.
fn in_flight<'a>(projection: &'a Value, key: &str) -> &'a Value {
    &projection["status"]["task"][key]
}

#[test]
fn legacy_read_status_projection_lays_in_flight_task_fields_over_the_document() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let read = tree.read()??;
    let StateTask::Bare(task) = &read.document.task["PRFB-0001"] else {
        return Err("PRFB-0001 is a bare Task".into());
    };
    assert_eq!(task.status, "READY_TO_INTEGRATE");
    assert_eq!(task.revision, 5);
    assert_eq!(task.claimed_by.as_deref(), Some("OPERATOR"));
    assert_eq!(
        task.active_run_ref.as_deref(),
        Some("eawf://PRFB/PRFB/PRFB/run/RUN-00000001")
    );
    assert!(!task.intent.is_empty(), "the definition stays");
    assert_eq!(read.document.canonical_sequence, 51);
    let StateTask::Bare(draft) = &read.document.task["PRFB-0004"] else {
        return Err("PRFB-0004 is a bare Task".into());
    };
    assert_eq!(draft.status, "DRAFT");
    Ok(())
}

#[test]
fn legacy_read_status_projection_reads_its_previous_half_when_that_matches() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let projection = tree.generation_file("local/status.json");
    let rel = projection.strip_prefix(&tree.root)?.to_path_buf();
    tree.edit_document(&rel, |projection| {
        let base = projection["base"].clone();
        projection["base"] = Value::from("1".repeat(64));
        projection["previous"]["base"] = base.clone();
        projection["previous"]["projection"]["base"] = base;
        projection["previous"]["projection"]["status"]["task"]["PRFB-0001"]["status"] =
            Value::from("RUNNING");
        projection["previous"]["projection"]["status"]["task"]["PRFB-0001"]["revision"] =
            Value::from(4);
    })?;
    let read = tree.read()??;
    let StateTask::Bare(task) = &read.document.task["PRFB-0001"] else {
        return Err("PRFB-0001 is a bare Task".into());
    };
    assert_eq!((task.status.as_str(), task.revision), ("RUNNING", 4));
    Ok(())
}

#[test]
fn legacy_read_status_projection_of_another_document_skips_terminal_and_absent_rows() -> TestResult
{
    let tree = Tree::unpack("F2")?;
    let projection = tree.generation_file("local/status.json");
    let rel = projection.strip_prefix(&tree.root)?.to_path_buf();
    tree.edit_document(&rel, |projection| {
        let entry = in_flight(projection, "PRFB-0001").clone();
        projection["status"]["task"]["PRFB-0004"] = entry.clone();
        projection["status"]["task"]["PRFB-0099"] = entry;
    })?;
    tree.edit_generation_document(|document| {
        document["task"]["PRFB-0004"]["status"] = Value::from("COMPLETED");
    })?;
    let read = tree.read()??;
    let status = |key: &str| match &read.document.task[key] {
        StateTask::Bare(task) => (task.status.clone(), task.revision),
        other @ (StateTask::Enveloped(_) | StateTask::Continued(_)) => (format!("{other:?}"), 0),
    };
    // The edited document matches neither digest, so the projection is laid
    // over it as it stands.
    assert_eq!(status("PRFB-0001"), ("READY_TO_INTEGRATE".to_owned(), 5));
    assert_eq!(status("PRFB-0004"), ("COMPLETED".to_owned(), 1));
    assert!(!read.document.task.contains_key("PRFB-0099"));

    tree.edit_document(&rel, |projection| {
        projection["status"]["task"]["PRFB-0001"]["extra"] = Value::from(1);
    })?;
    assert!(matches!(
        tree.read()?,
        Err(LegacyError::Document { file, .. }) if file == rel
    ));
    fs::remove_file(&projection)?;
    let read = tree.read()??;
    assert!(matches!(
        &read.document.task["PRFB-0001"],
        StateTask::Bare(task) if task.status == "PLANNED"
    ));
    Ok(())
}

#[test]
fn legacy_read_status_projection_with_an_empty_previous_half() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let committed = tree.read()??.document.canonical_sequence;
    let projection = tree.generation_file("local/status.json");
    let rel = projection.strip_prefix(&tree.root)?.to_path_buf();
    tree.edit_document(&rel, |projection| {
        let base = projection["base"].clone();
        projection["base"] = Value::from("1".repeat(64));
        projection["previous"]["base"] = base.clone();
        projection["previous"]["projection"]["base"] = base;
        projection["previous"]["projection"]["status"] = serde_json::json!({});
    })?;
    let read = tree.read()??;
    assert!(matches!(
        &read.document.task["PRFB-0001"],
        StateTask::Bare(task) if task.status == "PLANNED" && task.revision == 2
    ));
    assert!(read.document.canonical_sequence <= committed);
    Ok(())
}

#[test]
fn legacy_read_status_file_without_a_base_replaces_the_task_rows() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let projection = tree.generation_file("local/status.json");
    let document: Value =
        serde_json::from_str(&fs::read_to_string(tree.generation_file("state.json"))?)?;
    let mut row = document["task"]["PRFB-0001"].clone();
    row["status"] = Value::from("RUNNING");
    row["revision"] = Value::from(7);
    let unbound = serde_json::json!({
        "canonical_sequence": 99,
        "run": {},
        "task": {"PRFB-0001": row},
    });
    fs::write(&projection, serde_json::to_vec_pretty(&unbound)?)?;
    let read = tree.read()??;
    let tasks = &read.document.task;
    assert_eq!(tasks.keys().collect::<Vec<_>>(), ["PRFB-0001"]);
    assert!(matches!(
        &tasks["PRFB-0001"],
        StateTask::Bare(task) if task.status == "RUNNING" && task.revision == 7
    ));
    assert_eq!(read.document.canonical_sequence, 99);
    Ok(())
}
