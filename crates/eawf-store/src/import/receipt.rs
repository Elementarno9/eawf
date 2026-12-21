//! The import receipt `.ea/local/runtime/import/receipt.json`: one element
//! per import in the order they ran, each naming the trees read, the rows
//! counted per collection with where they went, and the committed result.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use eawf_layout::Repo;
use eawf_model::seal::UtcTimestamp;
use serde::{Deserialize, Serialize};

use super::convert::Conversion;
use super::legacy::{Ledger, LegacyTree};
use super::native;
use crate::committed;
use crate::error::StoreError;
use crate::log::sha256_hex;

/// The only receipt format.
pub const RECEIPT_FORMAT: u32 = 1;

/// The receipt file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptFile {
    /// Always [`RECEIPT_FORMAT`].
    pub format: u32,
    /// One element per import, in the order they ran.
    pub imports: Vec<Receipt>,
}

/// One import's element of the receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// The generation id of the tree read.
    pub import: String,
    /// How the tree was imported.
    pub mode: Mode,
    /// The generation id of the `--from` tree; `None` without one.
    pub from_generation: Option<String>,
    /// Every source file read, with its digest and row count.
    pub sources: Vec<SourceFile>,
    /// The rows of each collection and where they went.
    pub counts: BTreeMap<String, Count>,
    /// The importer alias records written.
    pub aliases: usize,
    /// Each staged path; empty under `--shadow`.
    pub staged: Vec<Staged>,
    /// The bytes of `.ea/config.toml`, `.ea/rules.yaml` and every file
    /// under `.ea/state/` after the import, the size a commit adds.
    pub committed_bytes: u64,
    /// When the leak gate passed; `None` before it ran.
    pub at: Option<UtcTimestamp>,
    /// Each legacy value the converter changed to fit the new model.
    pub transforms: Vec<Transform>,
    /// The version of the tree's last release, kept as a `legacy.entity`
    /// record of collection `release` in the `state` stream; `None` when
    /// the tree released nothing.
    pub release: Option<String>,
}

/// One legacy value the converter changed to fit the new model; the
/// unchanged value stays in the row's legacy state record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transform {
    /// The key of the converted row, after any alias.
    pub key: String,
    /// The field changed.
    pub field: String,
    /// The legacy value's length in characters.
    pub original_length: usize,
    /// Why it was changed, such as `title over the 72-character cap`.
    pub reason: String,
}

/// How a tree is imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// A 0.7 repository converted in place.
    Convert,
    /// A managed repository merged with the `--from` tree.
    Merge,
    /// A 0.7 tree converted into the instance's shadow folder.
    Shadow,
}

/// One source file read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFile {
    /// The tree the file belongs to.
    pub tree: SourceTree,
    /// The file, relative to that tree's main checkout, with `/`
    /// separators.
    pub path: String,
    /// The lowercase hex sha256 of its bytes when read.
    pub sha256: String,
    /// Its rows: its line count, or 1 for a JSON document.
    pub rows: usize,
}

/// Which tree a source file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceTree {
    /// The tree `--repo` names.
    Repo,
    /// The tree `--from` names.
    From,
}

/// The rows of one collection and where they went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Count {
    /// The rows read: the COMPLETED Milestones for `milestone`, the ACTIVE
    /// and SUPERSEDED Decisions for `decision`, and the lines read for
    /// every other collection.
    pub source: usize,
    /// The seals, Decision rows or `state` records written for them; 0
    /// for a collection that is archived or not imported.
    pub written: usize,
    /// Where they went.
    pub destination: Destination,
}

/// Where the rows of a collection go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// One seal per COMPLETED Milestone.
    Seal,
    /// One `decisions.jsonl` row per ACTIVE or SUPERSEDED Decision.
    Decisions,
    /// Records of the local `state` stream.
    State,
    /// The local archive of the 0.7 layout.
    Archive,
    /// Nothing.
    NotImported,
}

/// One staged path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Staged {
    /// The path, relative to the main checkout, with `/` separators.
    pub path: String,
    /// The sha256 of the staged bytes; `None` for a staged removal.
    pub sha256: Option<String>,
}

/// Why the receipt could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ReceiptError {
    /// The file cannot be read.
    #[error("{}: {reason}", path.display())]
    Io {
        /// The receipt file.
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// The file is not a receipt of format 1.
    #[error("{}: {reason}", path.display())]
    Shape {
        /// The receipt file.
        path: PathBuf,
        /// What the file breaks.
        reason: String,
    },
}

impl ReceiptFile {
    /// The receipt file, relative to the main checkout.
    #[must_use]
    pub fn relative_path() -> PathBuf {
        native(Repo::IMPORT_DIR_REL).join("receipt.json")
    }

    /// Reads the receipt of `repo`; an absent file holds no import.
    ///
    /// # Errors
    ///
    /// [`ReceiptError::Io`] when the file cannot be read and
    /// [`ReceiptError::Shape`] when it is not a receipt of format 1.
    pub fn read(repo: &Repo) -> Result<Self, ReceiptError> {
        let path = repo.main_root.join(Self::relative_path());
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    format: RECEIPT_FORMAT,
                    imports: Vec::new(),
                });
            }
            Err(error) => {
                return Err(ReceiptError::Io {
                    path,
                    reason: error.to_string(),
                });
            }
        };
        let file: Self = serde_json::from_str(&text).map_err(|error| ReceiptError::Shape {
            path: path.clone(),
            reason: error.to_string(),
        })?;
        if file.format != RECEIPT_FORMAT {
            return Err(ReceiptError::Shape {
                path,
                reason: format!("format {} is not {RECEIPT_FORMAT}", file.format),
            });
        }
        Ok(file)
    }

    /// Returns the element of the import `import`, if it ran before.
    #[must_use]
    pub fn element(&self, import: &str) -> Option<&Receipt> {
        self.imports.iter().find(|element| element.import == import)
    }

    /// Replaces the element of `receipt`'s import, or appends it when that
    /// import has none.
    pub fn put(&mut self, receipt: Receipt) {
        match self
            .imports
            .iter_mut()
            .find(|element| element.import == receipt.import)
        {
            Some(element) => *element = receipt,
            None => self.imports.push(receipt),
        }
    }

    /// Writes the whole receipt into `repo` by temporary file and rename.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] when the folder or the file cannot be written.
    pub fn write(&self, repo: &Repo) -> Result<(), StoreError> {
        // Serializing strings, integers, maps and unit variants cannot fail.
        let mut bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        bytes.push(b'\n');
        committed::write_file(repo, &Self::relative_path(), &bytes, None)
    }
}

/// Lists every source file of `tree`, whose main checkout is `root`, with
/// its digest and rows, in collection order.
///
/// # Errors
///
/// [`StoreError::Io`] when a file read for its digest cannot be read.
pub(crate) fn source_files(
    tree: &LegacyTree,
    root: &Path,
    label: SourceTree,
) -> Result<Vec<SourceFile>, StoreError> {
    let mut files = vec![(tree.document_path.clone(), 1)];
    files.extend(tree.status_path.iter().map(|rel| (rel.clone(), 1)));
    for (_, rows) in collection_files(tree) {
        files.extend(rows);
    }
    files
        .into_iter()
        .map(|(rel, rows)| {
            let path = root.join(&rel);
            let bytes = fs::read(&path).map_err(|error| StoreError::io(&path, &error))?;
            Ok(SourceFile {
                tree: label,
                path: slash(&rel),
                sha256: sha256_hex(&bytes),
                rows,
            })
        })
        .collect()
}

/// Counts the rows of every collection of `tree` that has a file, and of
/// its generation document's campaigns, sandbox policies and Track
/// outcomes when it holds any, with the destination the importer's mapping
/// gives it;
/// `written` is 0 until the step that writes the collection sets it. The Milestone and Decision
/// counts are those `conversion` seals and rules, so the receipt and the
/// converter cannot disagree.
#[must_use]
pub(crate) fn counts(tree: &LegacyTree, conversion: &Conversion) -> BTreeMap<String, Count> {
    let document = &tree.document;
    let kinds = [
        ("campaign", document.campaign.len()),
        ("sandbox_policy", document.sandbox_policy.len()),
        ("track_outcome", document.track_outcome.len()),
    ];
    let rows = kinds
        .into_iter()
        .filter(|(_, rows)| *rows > 0)
        .map(|(kind, rows)| {
            (
                kind.to_owned(),
                Count {
                    source: rows,
                    written: 0,
                    destination: Destination::State,
                },
            )
        });
    collection_files(tree)
        .into_iter()
        .filter(|(_, files)| !files.is_empty())
        .map(|(collection, files)| {
            let (source, destination) = match collection {
                "milestone" => (conversion.seal_count(), Destination::Seal),
                "decision" => (conversion.decision_count(), Destination::Decisions),
                "batch" | "task" | "memory" => {
                    (files.iter().map(|(_, rows)| rows).sum(), Destination::State)
                }
                "change"
                | "event"
                | "rewrite_map"
                | "release_record"
                | "release_checkpoint_receipt"
                | "release"
                | "conformance_stage"
                | "release_train_advance" => (
                    files.iter().map(|(_, rows)| rows).sum(),
                    Destination::NotImported,
                ),
                _ => (
                    files.iter().map(|(_, rows)| rows).sum(),
                    Destination::Archive,
                ),
            };
            (
                collection.to_owned(),
                Count {
                    source,
                    written: 0,
                    destination,
                },
            )
        })
        .chain(rows)
        .collect()
}

/// The files of each collection of `tree` with their rows, the ledgers in
/// name order, then the change history, the release and event stores and
/// the rewrite map.
fn collection_files(tree: &LegacyTree) -> Vec<(&'static str, Vec<(PathBuf, usize)>)> {
    fn ledger<P>(ledger: &Ledger<P>) -> Vec<(PathBuf, usize)> {
        ledger
            .sources
            .iter()
            .map(|source| (source.path.clone(), source.rows.len()))
            .collect()
    }
    fn store<T>(source: Option<&super::legacy::Source<T>>) -> Vec<(PathBuf, usize)> {
        source
            .map(|source| (source.path.clone(), source.rows.len()))
            .into_iter()
            .collect()
    }
    let ledgers = &tree.ledgers;
    let releases = &tree.releases;
    vec![
        ("actual", ledger(&ledgers.actual)),
        ("artifact", ledger(&ledgers.artifact)),
        ("audit", ledger(&ledgers.audit)),
        ("batch", ledger(&ledgers.batch)),
        ("campaign_finding", ledger(&ledgers.campaign_finding)),
        ("decision", ledger(&ledgers.decision)),
        ("estimate", ledger(&ledgers.estimate)),
        ("evidence", ledger(&ledgers.evidence)),
        ("incident", ledger(&ledgers.incident)),
        ("legacy", ledger(&ledgers.legacy)),
        ("memory", ledger(&ledgers.memory)),
        ("milestone", ledger(&ledgers.milestone)),
        ("receipt", ledger(&ledgers.receipt)),
        (
            "run",
            ledgers
                .run
                .iter()
                .map(|counted| (counted.path.clone(), counted.rows))
                .collect(),
        ),
        ("task", ledger(&ledgers.task)),
        (
            "change",
            tree.history
                .iter()
                .map(|source| (source.path.clone(), source.rows.len()))
                .collect(),
        ),
        ("release_record", store(releases.record.as_ref())),
        (
            "release_checkpoint_receipt",
            store(releases.checkpoint_receipt.as_ref()),
        ),
        ("release", store(releases.release.as_ref())),
        (
            "conformance_stage",
            store(releases.conformance_stage.as_ref()),
        ),
        (
            "release_train_advance",
            store(releases.train_advance.as_ref()),
        ),
        (
            "event",
            releases
                .event
                .iter()
                .map(|counted| (counted.path.clone(), counted.rows))
                .collect(),
        ),
        ("rewrite_map", store(tree.rewrite_pairs.as_ref())),
    ]
}

/// Writes `rel` with `/` separators, as the receipt and the dry run name
/// paths on every system.
pub(crate) fn slash(rel: &Path) -> String {
    rel.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
