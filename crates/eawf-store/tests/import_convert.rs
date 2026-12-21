//! The conversion of 0.7.4 fixture trees into seals and the Decision file:
//! one seal per COMPLETED Milestone with no digest, one Decision row per
//! ACTIVE or SUPERSEDED Decision, the long-ruling stop, the hand-over
//! renumbering and the merge refusal of a shared key, and the scrub of
//! personal data.
//!
//! Each test unpacks its archive into a temporary folder and edits only
//! that copy, so the fixtures folder is never written. Literals that would
//! read as personal data are joined at run time, so this file holds none.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::ProjectCode;
use eawf_store::committed;
use eawf_store::import::convert::{Collision, Conversion, ConvertError, Counterpart, prepare};
use eawf_store::import::legacy::{LegacyTree, read_tree};
use eawf_store::import::receipt::Transform;
use eawf_store::import::scrub::{REDACTED, scrub_text};
use eawf_store::log::Log;
use eawf_store::record::{AliasKind, Body, ImportAlias, Payload, Record, WriterInfo};
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/legacy");

/// The generation folder of F5 and F5-phases.
const F5_GENERATION: &str = ".ea/generations/gen-ca819f3245bf71a8";

/// The seal keys spec 02 check 5 refuses outside the `imported` block.
const DIGEST_KEYS: [&str; 8] = [
    "seal_digest",
    "batches",
    "version",
    "sealed_at",
    "merged_tree",
    "previous",
    "digests",
    "digest",
];

/// An unpacked copy of one fixture tree.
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

    fn repo(&self) -> Repo {
        Repo {
            main_root: self.root.clone(),
            class: Class::Legacy07,
        }
    }

    fn read(&self) -> Result<LegacyTree, Box<dyn Error>> {
        Ok(read_tree(&self.repo())?)
    }

    /// Replaces `from` by `to` in every JSON file under `.ea/`, so a key
    /// is renamed in every row that names it.
    fn rename(&self, from: &str, to: &str) -> TestResult {
        for path in files(&self.root.join(".ea"))? {
            let is_json = path
                .extension()
                .is_some_and(|ext| ext == "json" || ext == "jsonl");
            if is_json {
                let text = fs::read_to_string(&path)?;
                if text.contains(from) {
                    fs::write(&path, text.replace(from, to))?;
                }
            }
        }
        Ok(())
    }

    /// Appends to F5's Decision ledger a copy of one of its ACTIVE rows with
    /// the key, title and ruling given.
    fn add_decision(&self, key: &str, title: &str, ruling: &str) -> TestResult {
        let ledger = self
            .root
            .join(F5_GENERATION)
            .join("ledger")
            .join("decision.jsonl");
        let text = fs::read_to_string(&ledger)?;
        let line = text
            .lines()
            .find(|line| line.contains("\"record_key\":\"D74\""))
            .ok_or("F5 holds D74")?;
        let mut row: Value = serde_json::from_str(line)?;
        row["record_key"] = key.into();
        let decision = &mut row["payload"]["payload"];
        decision["key"] = key.into();
        decision["title"] = title.into();
        decision["decision"] = ruling.into();
        fs::write(&ledger, format!("{text}{}\n", serde_json::to_string(&row)?))?;
        Ok(())
    }
}

/// Every file under `dir`, recursively; an absent folder has none.
fn files(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut found = Vec::new();
    if !dir.exists() {
        return Ok(found);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(files(&path)?);
        } else {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

/// The text and digest-free state of every file under `dir`.
fn snapshot(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    files(dir)?
        .into_iter()
        .map(|path| Ok((fs::read(&path)?, path)))
        .map(|pair: Result<_, Box<dyn Error>>| pair.map(|(bytes, path)| (path, bytes)))
        .collect()
}

/// Whether `text` holds a `sha256:` prefix or a run of 40 lowercase hex
/// characters, as spec 14 check 9's grep looks for.
fn holds_digest(text: &str) -> bool {
    let mut run = 0;
    text.contains("sha256:")
        || text.bytes().any(|byte| {
            run = if byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) {
                run + 1
            } else {
                0
            };
            run >= 40
        })
}

/// Every object key under `value`, at any depth.
fn object_keys(value: &Value, keys: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                keys.push(key.clone());
                object_keys(item, keys);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| object_keys(item, keys)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// The seal files under `.ea/state/`, by file name.
fn seal_files(root: &Path) -> Result<BTreeMap<String, Value>, Box<dyn Error>> {
    let mut seals = BTreeMap::new();
    for path in files(&root.join(".ea").join("state"))? {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("seal file name")?
            .to_owned();
        if name.starts_with("MLS-") {
            seals.insert(name, serde_json::from_str(&fs::read_to_string(&path)?)?);
        }
    }
    Ok(seals)
}

fn decision_lines(root: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let path = root.join(".ea").join("state").join("decisions.jsonl");
    fs::read_to_string(path)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn exit_of(error: &ConvertError) -> Option<ExitCode> {
    error.code().exit()
}

/// Writes the state records, seals and Decision rows of `conversion`
/// into the repository of `tree`.
fn write(tree: &Tree, conversion: &Conversion) -> TestResult {
    let repo = tree.repo();
    let project: ProjectCode = tree.read()?.project.code.parse()?;
    let writer = WriterInfo {
        version: "0.1.0-dev.3".parse()?,
        instance: Instance::parse("default")?,
    };
    let log = Log::open(&repo, project, writer, |_| {})?;
    conversion.write_state(&repo, log)?;
    conversion.write_committed(&repo)?;
    Ok(())
}

/// Converts the unpacked `tree` on its own and writes it.
fn convert_alone(tree: &Tree) -> TestResult {
    write(tree, &prepare(&tree.read()?, Counterpart::Alone)?)
}

/// The inline bodies of the `state` stream of `tree`, segment headers
/// excluded.
fn state_bodies(tree: &Tree) -> Result<Vec<Body>, Box<dyn Error>> {
    let state: Vec<Record> = committed::read(&tree.repo())?.state;
    Ok(state
        .into_iter()
        .filter_map(|record| match record.payload {
            Payload::Inline(Body::SegmentOpen(_)) | Payload::Blob { .. } => None,
            Payload::Inline(body) => Some(body),
        })
        .collect())
}

/// The log folder of `tree`.
fn log_dir(tree: &Tree) -> Result<PathBuf, Box<dyn Error>> {
    Ok(tree.repo().runtime(RuntimeKind::Log)?)
}

/// Asserts spec 14 checks 8 and 9 and spec 02 check 5 on a converted tree
/// with `completed` COMPLETED Milestones and `ruled` ACTIVE or SUPERSEDED
/// Decisions.
fn assert_committed_files(tree: &Tree, completed: usize, ruled: usize) -> TestResult {
    let seals = seal_files(&tree.root)?;
    assert_eq!(seals.len(), completed);
    for (name, seal) in &seals {
        assert!(seal["imported"].is_object(), "{name} has an imported block");
        assert_eq!(seal["imported"]["from"], "0.7.4");
        assert_eq!(seal["approvals"], Value::Array(Vec::new()), "{name}");
        assert_eq!(seal["format"], 2, "{name}");
        let mut keys = Vec::new();
        for (field, value) in seal.as_object().ok_or("a seal is an object")? {
            if field != "imported" {
                keys.push(field.clone());
                object_keys(value, &mut keys);
            }
        }
        for key in DIGEST_KEYS {
            assert!(!keys.iter().any(|found| found == key), "{name} names {key}");
        }
    }
    for path in files(&tree.root.join(".ea").join("state"))? {
        assert!(
            !holds_digest(&fs::read_to_string(&path)?),
            "{} holds a digest",
            path.display()
        );
    }
    assert_eq!(decision_lines(&tree.root)?.len(), ruled);
    let read = committed::read(&tree.repo())?;
    assert_eq!(read.seals.len(), completed);
    assert_eq!(read.decisions.len(), ruled);
    Ok(())
}

#[test]
fn convert_seals_one_per_completed_milestone_without_a_digest() -> TestResult {
    let tree = Tree::unpack("F5")?;
    convert_alone(&tree)?;
    // F5: three COMPLETED Milestones; Decisions ACTIVE 29
    // and SUPERSEDED 12 by effective status.
    assert_committed_files(&tree, 3, 41)?;

    let seals = seal_files(&tree.root)?;
    let seal = &seals["MLS-0110.json"];
    assert_eq!(seal["track"], "TRK-EAWF-CORE");
    assert_eq!(seal["plan"]["revision"], "PRV-0355");
    assert_eq!(seal["plan"]["approved_at"], "2026-11-18T01:41:55Z");
    let batches = seal["imported"]["batches"]
        .as_object()
        .ok_or("batches is a map")?;
    assert_eq!(batches.len(), 7);
    assert_eq!(batches["BAT-0411"], serde_json::json!(["EAWF-0778"]));
    let tasks = seal["tasks"].as_array().ok_or("tasks is a list")?;
    assert_eq!(tasks.len(), 12);
    assert!(tasks.iter().all(|task| task["status"] == "COMPLETED"));
    assert!(
        tasks
            .iter()
            .flat_map(|task| task["criteria"].as_array().into_iter().flatten())
            .all(|pair| pair[1] == "met")
    );
    assert_eq!(seal["high"]["milestone"], 110);
    assert_eq!(seal["high"]["batch"], 411);

    let bodies = state_bodies(&tree)?;
    let entity = |collection: &str, key: &str| {
        bodies.iter().find_map(|body| {
            if let Body::LegacyEntity(e) = body
                && e.collection == collection
                && e.key == key
            {
                Some(e.row.clone())
            } else {
                None
            }
        })
    };
    let stale = entity("plan_revision", "PRV-0355").ok_or("PRV-0355 is recorded")?;
    assert_eq!(stale["status"], "APPROVED");
    assert_eq!(stale["converted"]["status"], "SUPERSEDED");
    assert_eq!(stale["converted"]["reason"], "stale at import: APPROVED");
    let blob = stale["body"]["blob"].as_str().ok_or("the body is a blob")?;
    let hex = blob.strip_prefix("sha256:").ok_or("a blob digest")?;
    assert!(
        tree.repo()
            .runtime(RuntimeKind::Blobs)?
            .join(&hex[..2])
            .join(hex)
            .is_file()
    );
    assert_eq!(
        entity("plan_revision", "PRV-0331").ok_or("PRV-0331")?["status"],
        "APPLIED"
    );
    let task = entity("task", "EAWF-0767").ok_or("EAWF-0767 is recorded")?;
    assert_eq!(task["converted"]["batch"], "BAT-0405");
    assert_eq!(task["key"], "EAWF-0767", "the legacy row is kept whole");
    assert_eq!(task["criteria"][0]["gate_ids"], serde_json::json!(["G-01"]));
    let memory = bodies
        .iter()
        .filter(|b| matches!(b, Body::MemoryNote(_)))
        .count();
    assert_eq!(memory, 53, "one memory.note per memory ledger row");
    let refs: Vec<_> = bodies
        .iter()
        .filter_map(|body| {
            if let Body::LegacyRef(r) = body {
                Some(r)
            } else {
                None
            }
        })
        .collect();
    assert!(refs.iter().any(|r| {
        r.collection == "milestone"
            && r.key == "MLS-0110"
            && r.field == "accepted_binding.head_sha"
            && r.new.is_none()
    }));
    assert!(
        refs.iter()
            .any(|r| r.old.starts_with("sha256:") && r.field.ends_with("content_digest"))
    );
    Ok(())
}

#[test]
fn convert_seals_legacy_hashes_read_through_the_rewrite_map() -> TestResult {
    let tree = Tree::unpack("F5")?;
    // The head of the last Milestone's first accepted binding, and the commit a
    // rebind rewrote it into.
    let head = "a6c32c3fa5eeb89d04ab0e0ae36744c7707cb52f";
    let rewritten_into = "046dba5daf395e1b3ecc504c046dba5daf395e1b";
    let line = serde_json::json!({"old": head, "new": rewritten_into, "applied_at": "2026-12-01T00:00:00Z"});
    fs::write(
        tree.root
            .join(".ea")
            .join("store")
            .join("rewrite_map.jsonl"),
        format!("{line}\n"),
    )?;
    convert_alone(&tree)?;
    let rewritten = state_bodies(&tree)?.into_iter().find_map(|body| {
        if let Body::LegacyRef(r) = body
            && r.old == head
            && r.field == "accepted_binding.head_sha"
        {
            Some(r)
        } else {
            None
        }
    });
    let rewritten = rewritten.ok_or("the rewritten head is recorded")?;
    assert_eq!(rewritten.new.as_deref(), Some(rewritten_into));
    Ok(())
}

#[test]
fn convert_seals_legacy_phases_take_the_next_free_milestone_keys() -> TestResult {
    let tree = Tree::unpack("F5-phases")?;
    let conversion = prepare(&tree.read()?, Counterpart::Alone)?;
    let moved: Vec<&ImportAlias> = conversion
        .aliases()
        .iter()
        .filter(|alias| alias.kind != AliasKind::Decision)
        .collect();
    let pairs: Vec<(AliasKind, &str, &str)> = moved
        .iter()
        .map(|alias| (alias.kind, alias.old_key.as_str(), alias.new_key.as_str()))
        .collect();
    assert_eq!(
        pairs[..3],
        [
            (AliasKind::Milestone, "P00", "MLS-0111"),
            (AliasKind::Milestone, "P36", "MLS-0112"),
            (AliasKind::Batch, "P36-I01", "BAT-0412"),
        ]
    );
    assert_eq!(pairs.len(), 3 + 14, "P36-I01 holds 14 Tasks");
    assert_eq!(pairs[3], (AliasKind::Task, "P36-I01-W01", "EAWF-0779"));
    write(&tree, &conversion)?;
    assert_committed_files(&tree, 5, 41)?;
    let aliases: Vec<ImportAlias> = state_bodies(&tree)?
        .into_iter()
        .filter_map(|body| {
            if let Body::ImportAlias(alias) = body {
                Some(alias)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(aliases, conversion.aliases());

    let seals = seal_files(&tree.root)?;
    assert!(!seals.contains_key("P36.json"));
    let p36 = &seals["MLS-0112.json"];
    assert_eq!(p36["plan"]["revision"], "PRV-0000");
    assert_eq!(p36["imported"]["version"], "0.7.0");
    let members = p36["imported"]["batches"]["BAT-0412"]
        .as_array()
        .ok_or("BAT-0412 lists its Tasks")?;
    assert_eq!(members.len(), 14);
    assert_eq!(seals["MLS-0111.json"]["tasks"], Value::Array(Vec::new()));
    for seal in seals.values() {
        assert_eq!(seal["high"]["milestone"], 112);
        assert_eq!(seal["high"]["batch"], 412);
    }
    Ok(())
}

#[test]
fn convert_decisions_ruling_over_1000_characters_stops_with_exit_2() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.add_decision("D200", "Keep the long ruling", &"r".repeat(1_001))?;
    let before = snapshot(&tree.root.join(".ea"))?;
    let error = prepare(&tree.read()?, Counterpart::Alone)
        .err()
        .ok_or("a 1,001-character ruling converted")?;
    assert!(matches!(
        &error,
        ConvertError::RulingTooLong { key, length: 1_001 } if key == "D200"
    ));
    assert_eq!(error.code(), ErrorCode::RulingTooLong);
    assert_eq!(exit_of(&error), Some(ExitCode::ValidationError));
    assert!(error.to_string().starts_with("ruling_too_long: D200 1001"));
    assert_eq!(snapshot(&tree.root.join(".ea"))?, before);

    let tree = Tree::unpack("F5")?;
    tree.add_decision("D200", "Keep the long ruling", &"r".repeat(1_000))?;
    convert_alone(&tree)?;
    assert_eq!(decision_lines(&tree.root)?.len(), 42);
    Ok(())
}

#[test]
fn convert_decisions_empty_rulings_load_and_obsolete_or_proposed_get_no_row() -> TestResult {
    let tree = Tree::unpack("F5")?;
    convert_alone(&tree)?;
    let lines = decision_lines(&tree.root)?;
    let empty: Vec<&Value> = lines.iter().filter(|line| line["ruling"] == "").collect();
    assert!(
        !empty.is_empty(),
        "the carried-over Decisions have no ruling"
    );
    assert!(empty.iter().all(|line| line["by"] == "operator"));
    let keys: Vec<&str> = lines
        .iter()
        .filter_map(|line| line["key"].as_str())
        .collect();
    for absent in ["D88", "D89", "D90", "D91", "D97", "D99"] {
        assert!(!keys.contains(&absent), "{absent} is OBSOLETE or PROPOSED");
    }
    let numbers: Vec<u32> = keys
        .iter()
        .filter_map(|key| key.strip_prefix('D')?.parse().ok())
        .collect();
    assert!(
        numbers.windows(2).all(|pair| pair[0] < pair[1]),
        "key order"
    );
    let d94 = lines
        .iter()
        .find(|line| line["key"] == "D94")
        .ok_or("D94 is ACTIVE")?;
    assert_eq!(d94["supersedes"], serde_json::json!(["D92"]));
    assert_eq!(d94["by"], "operator:OP-0001");
    let read = committed::read(&tree.repo())?;
    assert!(read.decisions.iter().any(|row| row.ruling.is_empty()));
    let legacy: BTreeMap<String, String> = state_bodies(&tree)?
        .into_iter()
        .filter_map(|body| {
            if let Body::LegacyDecision(d) = body {
                Some((d.key, d.status))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        legacy.len(),
        47,
        "every Decision keeps its full text locally"
    );
    for (key, status) in [
        ("D88", "OBSOLETE"),
        ("D97", "OBSOLETE"),
        ("D99", "PROPOSED"),
    ] {
        assert_eq!(legacy.get(key).map(String::as_str), Some(status), "{key}");
    }
    let runs: Vec<PathBuf> = files(&log_dir(&tree)?)?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("run"))
        })
        .collect();
    assert!(
        runs.is_empty(),
        "the Run ledger of 712 rows reaches no run stream: {runs:?}"
    );

    let f4 = Tree::unpack("F4")?;
    convert_alone(&f4)?;
    assert_eq!(decision_lines(&f4.root)?.len(), 0, "D01 is PROPOSED");
    let proposed = state_bodies(&f4)?.into_iter().any(
        |body| matches!(body, Body::LegacyDecision(d) if d.key == "D01" && d.status == "PROPOSED"),
    );
    assert!(proposed, "D01 is a legacy.decision record only");
    Ok(())
}

#[test]
fn convert_keys_hand_over_renumbers_a_key_in_both_trees() -> TestResult {
    let from = Tree::unpack("F5")?;
    let fresh = Tree::unpack("F4")?;
    fresh.rename("MLS-0001", "MLS-0110")?;
    let conversion = prepare(&fresh.read()?, Counterpart::HandOver(&from.read()?))?;
    assert_eq!(
        conversion.aliases(),
        [ImportAlias {
            kind: AliasKind::Milestone,
            old_key: "MLS-0110".to_owned(),
            new_key: "MLS-0111".to_owned(),
        }]
    );
    let alone = prepare(&fresh.read()?, Counterpart::Alone)?;
    assert!(alone.aliases().is_empty(), "no key moves without --from");

    write(&fresh, &conversion)?;
    let bodies = state_bodies(&fresh)?;
    let aliases: Vec<&ImportAlias> = bodies
        .iter()
        .filter_map(|body| {
            if let Body::ImportAlias(alias) = body {
                Some(alias)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(aliases, conversion.aliases().iter().collect::<Vec<_>>());
    let milestones: Vec<&str> = bodies
        .iter()
        .filter_map(|body| {
            if let Body::LegacyEntity(e) = body
                && e.collection == "milestone"
            {
                Some(e.key.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(milestones, ["MLS-0111"]);
    let batch_names_new_key = bodies.iter().any(|body| {
        matches!(body, Body::LegacyEntity(e) if e.collection == "batch" && e.row["converted"]["milestone"] == "MLS-0111")
    });
    assert!(batch_names_new_key, "converted records name the new key");
    Ok(())
}

#[test]
fn convert_keys_merge_refuses_a_shared_batch_and_writes_nothing() -> TestResult {
    let repo = Tree::unpack("F5")?;
    repo.rename("BAT-0405", "BAT-0500")?;
    convert_alone(&repo)?;
    let legacy = Tree::unpack("F4")?;
    legacy.rename("BAT-0001", "BAT-0500")?;

    let before = snapshot(&repo.root.join(".ea"))?;
    let tiers = committed::read(&repo.repo())?;
    let error = prepare(&legacy.read()?, Counterpart::Merge(&tiers))
        .err()
        .ok_or("a shared Batch key merged")?;
    let ConvertError::KeyCollision { keys } = &error else {
        return Err(format!("expected a key collision, got {error}").into());
    };
    assert_eq!(
        keys,
        &[Collision {
            kind: AliasKind::Batch,
            key: "BAT-0500".to_owned(),
        }]
    );
    assert_eq!(error.code(), ErrorCode::ImportKeyCollision);
    assert_eq!(exit_of(&error), Some(ExitCode::InternalError));
    assert!(error.to_string().contains("batch BAT-0500"));
    assert_eq!(snapshot(&repo.root.join(".ea"))?, before);

    let clean = Tree::unpack("F4")?;
    let conversion = prepare(&clean.read()?, Counterpart::Merge(&tiers))?;
    assert!(conversion.aliases().is_empty());

    // A key held only by a state record collides too: F2's Batch belongs
    // to a CANCELLED Milestone, so no seal names it.
    let cancelled = Tree::unpack("F2")?;
    cancelled.rename("BAT-0001", "BAT-0600")?;
    convert_alone(&cancelled)?;
    assert!(seal_files(&cancelled.root)?.is_empty());
    let legacy = Tree::unpack("F5")?;
    legacy.rename("BAT-0100", "BAT-0600")?;
    let tiers = committed::read(&cancelled.repo())?;
    let error = prepare(&legacy.read()?, Counterpart::Merge(&tiers))
        .err()
        .ok_or("a Batch held only in the log merged")?;
    assert!(error.to_string().contains("batch BAT-0600"), "{error}");
    Ok(())
}

#[test]
fn convert_scrub_replaces_personal_data_in_imported_rows() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let address = ["a.person", "@", "mail-box.co"].concat();
    let home = ["/", "home/alice/work/eawf"].concat();
    let host = ["build-box.", "local"].concat();
    let ruling = format!("Mail {address} about {home} on {host} today");
    tree.add_decision("D201", &format!("Ask {address}"), &ruling)?;
    convert_alone(&tree)?;

    let lines = decision_lines(&tree.root)?;
    let row = lines
        .iter()
        .find(|line| line["key"] == "D201")
        .ok_or("D201 is ACTIVE")?;
    assert_eq!(
        row["ruling"],
        format!("Mail {REDACTED} about {REDACTED} on {REDACTED} today")
    );
    assert_eq!(row["title"], format!("Ask {REDACTED}"));
    let state = log_dir(&tree)?.join("state.jsonl");
    let written = files(&tree.root.join(".ea").join("state"))?
        .into_iter()
        .chain([state]);
    for path in written {
        let text = fs::read_to_string(&path)?;
        for literal in [&address, &home, &host] {
            assert!(!text.contains(literal.as_str()), "{}", path.display());
        }
        for line in text.lines() {
            assert_eq!(
                scrub_text(line),
                line,
                "{} holds personal data",
                path.display()
            );
        }
    }
    Ok(())
}

#[test]
fn convert_reads_a_fresh_tree_whose_state_holds_no_unused_kind() -> TestResult {
    // A tree straight after `eawf init` holds only these four keys in its
    // generation document; every kind it never used is absent.
    let tree = Tree::unpack("F2")?;
    let generations = tree.root.join(".ea").join("generations");
    let mut documents = 0;
    for entry in fs::read_dir(&generations)? {
        let path = entry?.path().join("state.json");
        if !path.is_file() {
            continue;
        }
        let document: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        let fresh: serde_json::Map<String, Value> = document
            .as_object()
            .ok_or("the document is an object")?
            .iter()
            .filter(|(key, _)| {
                [
                    "canonical_sequence",
                    "project",
                    "repository",
                    "schema_version",
                ]
                .contains(&key.as_str())
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(fresh.len(), 4, "{}", path.display());
        fs::write(&path, serde_json::to_vec_pretty(&fresh)?)?;
        documents += 1;
    }
    assert_eq!(documents, 1);

    let legacy = tree.read()?;
    assert_eq!(legacy.project.code, "PRFB");
    convert_alone(&tree)?;
    assert!(seal_files(&tree.root)?.is_empty());
    assert!(decision_lines(&tree.root)?.is_empty());
    Ok(())
}

#[test]
fn convert_decisions_title_over_72_characters_is_shortened_and_kept_whole_locally() -> TestResult {
    let long = "Keep the widget catalogue in one sorted file so every reader finds items";
    let long = format!("{long} fast");
    assert_eq!(long.chars().count(), 77);
    let fits =
        "Keep each widget list sorted by name so that every reader finds the item".to_owned();
    assert_eq!(fits.chars().count(), 72);
    let tree = Tree::unpack("F5")?;
    tree.add_decision("D200", &long, "Ruled.")?;
    tree.add_decision("D201", &fits, "Ruled.")?;
    let conversion = prepare(&tree.read()?, Counterpart::Alone)?;
    assert_eq!(
        conversion.transforms(),
        [Transform {
            key: "D200".to_owned(),
            field: "title".to_owned(),
            original_length: 77,
            reason: "title over the 72-character cap".to_owned(),
        }]
    );
    write(&tree, &conversion)?;
    let lines = decision_lines(&tree.root)?;
    let title = |key: &str| {
        lines
            .iter()
            .find(|line| line["key"] == key)
            .and_then(|line| line["title"].as_str())
            .map(str::to_owned)
    };
    assert_eq!(
        title("D200").as_deref(),
        Some("Keep the widget catalogue in one sorted file so every reader finds...")
    );
    assert_eq!(title("D201"), Some(fits));
    let full = state_bodies(&tree)?.into_iter().find_map(|body| {
        if let Body::LegacyDecision(d) = body
            && d.key == "D200"
        {
            d.row["title"].as_str().map(str::to_owned)
        } else {
            None
        }
    });
    assert_eq!(full, Some(long));
    Ok(())
}

#[test]
fn convert_enveloped_task_with_a_continuation_keeps_it_in_its_state_record() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let document = tree.root.join(F5_GENERATION).join("state.json");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&document)?)?;
    let continuation = serde_json::json!([{
        "actor": "OPERATOR",
        "at": "2026-10-01T00:00:00Z",
        "evidence_refs": [],
        "from_status": "DRAFT",
        "gate_receipts": [],
        "reason": "Replaced by a later Task",
        "to_status": "DROPPED"
    }]);
    state["task"]["B029"]["continuation"] = continuation.clone();
    fs::write(&document, serde_json::to_vec_pretty(&state)?)?;
    convert_alone(&tree)?;
    let task = state_bodies(&tree)?
        .into_iter()
        .find_map(|body| {
            if let Body::LegacyEntity(e) = body
                && e.collection == "task"
                && e.key == "B029"
            {
                Some(e.row)
            } else {
                None
            }
        })
        .ok_or("B029 has a state record")?;
    assert_eq!(task["continued"]["continuation"], continuation);
    assert_eq!(task["continued"]["status"], "DROPPED");
    assert_eq!(task["status"], "DROPPED");
    assert!(
        task["continuation"].is_null(),
        "the migrated record's own field"
    );
    Ok(())
}

#[test]
fn convert_in_flight_task_takes_the_status_of_the_local_projection() -> TestResult {
    let tree = Tree::unpack("F2")?;
    convert_alone(&tree)?;
    let task = state_bodies(&tree)?
        .into_iter()
        .find_map(|body| {
            if let Body::LegacyEntity(e) = body
                && e.collection == "task"
                && e.key == "PRFB-0001"
            {
                Some(e.row)
            } else {
                None
            }
        })
        .ok_or("PRFB-0001 has a state record")?;
    assert_eq!(task["status"], "READY_TO_INTEGRATE");
    assert_eq!(task["revision"], 5);
    assert_eq!(task["claimed_by"], "OPERATOR");
    Ok(())
}

#[test]
fn convert_last_release_becomes_a_legacy_release_record() -> TestResult {
    let tree = Tree::unpack("F5")?;
    convert_alone(&tree)?;
    let releases: Vec<(String, Value)> = state_bodies(&tree)?
        .into_iter()
        .filter_map(|body| {
            if let Body::LegacyEntity(e) = body
                && e.collection == "release"
            {
                Some((e.key, e.row))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(releases.len(), 1, "{releases:?}");
    let (key, row) = &releases[0];
    assert_eq!(key, "0.7.3");
    assert_eq!(row["version"], "0.7.3");
    assert!(row["tag"].is_string() || row["tag"].is_null());
    assert!(row["key"].is_string());

    let unreleased = Tree::unpack("F2")?;
    convert_alone(&unreleased)?;
    assert!(state_bodies(&unreleased)?.into_iter().all(|body| !matches!(
        body,
        Body::LegacyEntity(e) if e.collection == "release"
    )));
    Ok(())
}

#[test]
fn convert_document_kinds_campaign_sandbox_policy_and_track_outcome_become_legacy_entities()
-> TestResult {
    let tree = Tree::unpack("F5")?;
    let document = tree.root.join(F5_GENERATION).join("state.json");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&document)?)?;
    state["track_outcome"] = serde_json::json!({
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
    fs::write(&document, serde_json::to_vec_pretty(&state)?)?;
    convert_alone(&tree)?;
    let mut found: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for body in state_bodies(&tree)? {
        if let Body::LegacyEntity(e) = body {
            found.entry(e.collection).or_default().push((e.key, e.row));
        }
    }
    let keys = |collection: &str| -> Vec<String> {
        found
            .get(collection)
            .map(|rows| rows.iter().map(|(key, _)| key.clone()).collect())
            .unwrap_or_default()
    };
    assert_eq!(keys("campaign"), ["CAM-0002", "CAM-0004"]);
    assert_eq!(keys("sandbox_policy"), ["POL-1"]);
    assert_eq!(keys("track_outcome"), ["G01"]);
    let outcome = &found["track_outcome"][0].1;
    assert_eq!(outcome["payload"]["title"], "Ship the widget");
    assert_eq!(outcome["status"], "imported");
    assert_eq!(found["campaign"][0].1["key"], "CAM-0002");
    let policy = &found["sandbox_policy"][0].1;
    assert_eq!(policy["source_collection"], "sandbox_policies");
    Ok(())
}
