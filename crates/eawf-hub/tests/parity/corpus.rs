//! One recording of the parity corpus: `index.jsonl`, one row per
//! exchange, and one record file per exchange; beside the recordings, the
//! pre-exchange trees the RPC reads replay against. Every row and record is
//! checked before any exchange is classed, so a damaged corpus never yields
//! a partial replay.
//!
//! A record's `fixture.tree_sha256` is the digest of the tree before the
//! exchange, but a tree rebuilt from the seed log with eawf 0.7.4 cannot
//! match it: 0.7.4 writes wall-clock times into about nine of its state
//! files on `eawf init` and names an archive folder by the date. So each
//! tree archive is checked against the digest of the rebuilt tree that
//! its row in `trees/index.jsonl` names, computed the same way (sorted
//! pairs of path and file digest, `.git` and lock files left out), never
//! against the record's.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use super::sha256;

/// The only record format this harness reads.
const RECORD_FORMAT: u32 = 1;

/// A recording's file of index rows, and the trees folder's.
const INDEX: &str = "index.jsonl";

/// The folder of pre-exchange tree archives in a corpus folder.
const TREES: &str = "trees";

/// One row of `index.jsonl`.
#[expect(
    dead_code,
    reason = "via is checked for its shape; the replay sends no tapped frame through its verb"
)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexRow {
    /// `<fixture>-X<NNN>[.<k>]`, the same in every recording.
    pub exchange: String,
    /// The 0.7.4 name of the operation.
    pub operation: String,
    pub surface: Surface,
    /// The record file, relative to the recording folder.
    pub path: String,
    /// The digest of the record file, `sha256:` and 64 hex digits.
    pub sha256: String,
    /// The CLI exchange whose verb sent this RPC frame.
    pub via: Option<String>,
    /// What the exchange probes when it is not a plain success attempt.
    pub kind: Option<String>,
}

/// The surface an exchange was recorded on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Cli,
    Rpc,
}

/// One exchange record file, parsed to check its shape; the normaliser and
/// the comparison read the record as JSON.
#[expect(
    dead_code,
    reason = "the shape is checked here and the fields are read from the JSON value"
)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeRecord {
    pub record_format: u32,
    pub exchange: String,
    pub fixture: Fixture,
    pub eawf: Eawf,
    /// RFC 3339 UTC time of the exchange.
    pub recorded_at: String,
    pub surface: Surface,
    pub operation: String,
    pub context: RecordContext,
    /// Present exactly when `surface` is `cli`.
    pub cli: Option<Cli>,
    /// Present exactly when `surface` is `rpc`.
    pub rpc: Option<Rpc>,
    /// The request before any value drawn from the tree was filled in;
    /// absent for the frames a CLI verb sent.
    pub template: Option<Template>,
}

/// The fixture tree an exchange ran against.
#[expect(dead_code, reason = "the normaliser reads the record as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub id: String,
    pub seed_sha256: String,
    pub tree_sha256: String,
}

/// The recording binary.
#[expect(dead_code, reason = "the normaliser reads the record as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eawf {
    pub version: String,
}

/// The absolute folders of the recording that the path rule replaces.
#[expect(dead_code, reason = "the normaliser reads the record as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordContext {
    pub root: String,
    pub runtime: String,
    pub home: String,
    pub base: String,
}

/// A CLI exchange.
#[expect(dead_code, reason = "the comparison reads the record as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cli {
    pub argv: Vec<String>,
    /// Standard input, when the verb read one.
    pub stdin: Option<String>,
    pub exit: i32,
    /// The parsed `--json` document; null when stdout is not JSON.
    pub stdout: Value,
    /// The stdout text, only when it is not JSON.
    pub stdout_raw: Option<String>,
    pub stderr: String,
}

/// An RPC exchange: JSON-RPC 2.0 frames exactly as on the socket.
#[expect(dead_code, reason = "the comparison reads the record as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rpc {
    /// The frame sent; a string for a frame that is not JSON.
    pub request: Value,
    pub response: Value,
    /// The frames without an id the daemon pushed on a subscription.
    pub notifications: Option<Vec<Value>>,
}

/// The request as the fixture script wrote it, placeholders unfilled.
#[expect(dead_code, reason = "the normaliser reads the template as JSON")]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub argv: Option<Vec<String>>,
    pub stdin: Option<String>,
    pub method: Option<String>,
    pub params: Option<Value>,
    /// A frame sent as written, for the protocol refusals.
    pub raw: Option<Value>,
    pub capture: Option<Value>,
    pub stream: Option<Value>,
    /// The primary exchange of a variant.
    pub of: Option<String>,
}

/// An exchange whose index row and record passed every check.
#[derive(Debug)]
pub struct Exchange {
    pub row: IndexRow,
    /// The record file as JSON.
    pub record: Value,
}

/// One row of `trees/index.jsonl`: the archive of the tree an exchange ran
/// against.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeRow {
    pub exchange: String,
    /// The archive file, relative to the trees folder: a gzipped tar of
    /// the repository root without `.git`.
    pub archive: String,
    /// The digest of the rebuilt tree the archive holds.
    pub tree_sha256: String,
}

/// The pre-exchange trees of a corpus folder, by exchange.
#[derive(Debug)]
pub struct Trees {
    /// The trees folder.
    pub folder: PathBuf,
    pub rows: Vec<TreeRow>,
}

impl Trees {
    /// The row of `exchange`, if the corpus holds its tree.
    pub fn of(&self, exchange: &str) -> Option<&TreeRow> {
        self.rows.iter().find(|row| row.exchange == exchange)
    }
}

/// A defect of the corpus, reported before any exchange is classed.
#[derive(Debug, thiserror::Error)]
pub enum CorpusError {
    #[error("no recording named <date>-<n> under {}", corpus.display())]
    NoRecording { corpus: PathBuf },
    #[error("read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("row {line} of {}: {source}", index.display())]
    IndexRow {
        index: PathBuf,
        line: usize,
        source: serde_json::Error,
    },
    #[error("{} has digest {actual}, its index row names {expected}", path.display())]
    Digest {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("{}: {source}", path.display())]
    Record {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{} has record_format {found}, the harness reads {RECORD_FORMAT}", path.display())]
    RecordFormat { path: PathBuf, found: u32 },
    #[error("{} disagrees with its index row on {field}", path.display())]
    Inconsistent { path: PathBuf, field: &'static str },
    #[error("{}: {source}", path.display())]
    Mapping {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("two mapping entries name {operation}")]
    DuplicateEntry { operation: String },
    #[error("row {line} of {}: {source}", path.display())]
    Intended {
        path: PathBuf,
        line: usize,
        source: serde_json::Error,
    },
    #[error("row {line} of {} names no spec section, ruling or Decision in ref", path.display())]
    IntendedWithoutRef { path: PathBuf, line: usize },
    #[error("row {line} of {} names no path", path.display())]
    IntendedWithoutPath { path: PathBuf, line: usize },
    #[error("row {line} of {} names neither an operation nor an exchange", path.display())]
    IntendedUnscoped { path: PathBuf, line: usize },
    #[error("{exchange}: {operation} is neither an operation of the index nor mapped")]
    Unmapped { exchange: String, operation: String },
    #[error("{exchange}: the mapping names {rust_operation}, which the index lacks")]
    UnknownTarget {
        exchange: String,
        rust_operation: String,
    },
    #[error("{exchange} reads the tree, and the corpus holds no archive of it")]
    NoTree { exchange: String },
    #[error("row {line} of {}: {source}", index.display())]
    TreeRow {
        index: PathBuf,
        line: usize,
        source: serde_json::Error,
    },
}

/// Picks the recording a replay reads by default.
///
/// # Returns
///
/// The folder of the lexically greatest recording named `<date>-<n>` under
/// `<corpus>/corpus/`; folders named otherwise are not recordings.
///
/// # Errors
///
/// Returns [`CorpusError::Read`] when the folder cannot be listed and
/// [`CorpusError::NoRecording`] when it holds no recording.
pub fn newest_recording(corpus: &Path) -> Result<PathBuf, CorpusError> {
    let recordings = corpus.join("corpus");
    let read = |source| CorpusError::Read {
        path: recordings.clone(),
        source,
    };
    let mut newest: Option<String> = None;
    for entry in fs::read_dir(&recordings).map_err(read)? {
        let entry = entry.map_err(read)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_recording_name(&name)
            && entry.file_type().map_err(read)?.is_dir()
            && newest.as_ref().is_none_or(|current| name > *current)
        {
            newest = Some(name);
        }
    }
    newest
        .map(|name| recordings.join(name))
        .ok_or_else(|| CorpusError::NoRecording {
            corpus: corpus.to_path_buf(),
        })
}

/// Whether `name` has the shape `<YYYY-MM-DD>-<n>` of a recording folder.
fn is_recording_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
    };
    digits(0..4)
        && bytes.get(4) == Some(&b'-')
        && digits(5..7)
        && bytes.get(7) == Some(&b'-')
        && digits(8..10)
        && bytes.get(10) == Some(&b'-')
        && digits(11..bytes.len())
}

/// The record format alone, read before the closed record so that a
/// record of another format is reported as such rather than by its first
/// unknown field.
#[derive(Deserialize)]
struct FormatProbe {
    record_format: u32,
}

/// Loads and checks every exchange of the recording folder `recording`.
///
/// # Returns
///
/// The exchanges in index order.
///
/// # Errors
///
/// Returns every corpus error found: an unreadable file, an index row or a
/// record that does not parse into its closed type (an unknown field, a
/// surface other than `cli` or `rpc`), a record file whose digest differs
/// from its index row, a record format other than 1, and a record that
/// disagrees with its index row or carries the body of the other surface.
pub fn load(recording: &Path) -> Result<Vec<Exchange>, Vec<CorpusError>> {
    let index = recording.join(INDEX);
    let text = fs::read_to_string(&index).map_err(|source| {
        vec![CorpusError::Read {
            path: index.clone(),
            source,
        }]
    })?;
    let mut exchanges = Vec::new();
    let mut errors = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let checked = serde_json::from_str::<IndexRow>(line)
            .map_err(|source| CorpusError::IndexRow {
                index: index.clone(),
                line: number + 1,
                source,
            })
            .and_then(|row| {
                let record = read_record(recording, &row)?;
                Ok(Exchange { row, record })
            });
        match checked {
            Ok(exchange) => exchanges.push(exchange),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(exchanges)
    } else {
        Err(errors)
    }
}

/// Reads the record `row` names and checks it against the row.
fn read_record(recording: &Path, row: &IndexRow) -> Result<Value, CorpusError> {
    let path = recording.join(&row.path);
    let bytes = fs::read(&path).map_err(|source| CorpusError::Read {
        path: path.clone(),
        source,
    })?;
    let actual = sha256::digest(&bytes);
    if actual != row.sha256 {
        return Err(CorpusError::Digest {
            path,
            expected: row.sha256.clone(),
            actual,
        });
    }
    let parse_error = |source| CorpusError::Record {
        path: path.clone(),
        source,
    };
    let probe: FormatProbe = serde_json::from_slice(&bytes).map_err(parse_error)?;
    if probe.record_format != RECORD_FORMAT {
        return Err(CorpusError::RecordFormat {
            path,
            found: probe.record_format,
        });
    }
    let record: ExchangeRecord = serde_json::from_slice(&bytes).map_err(parse_error)?;
    let disagreement = if record.exchange != row.exchange {
        Some("exchange")
    } else if record.operation != row.operation {
        Some("operation")
    } else if record.surface != row.surface {
        Some("surface")
    } else {
        match (record.surface, &record.cli, &record.rpc) {
            (Surface::Cli, Some(_), None) | (Surface::Rpc, None, Some(_)) => None,
            (Surface::Cli, _, _) => Some("cli"),
            (Surface::Rpc, _, _) => Some("rpc"),
        }
    };
    match disagreement {
        Some(field) => Err(CorpusError::Inconsistent { path, field }),
        None => serde_json::from_slice(&bytes).map_err(parse_error),
    }
}

/// Loads the tree rows of the corpus folder `corpus`; a corpus without a
/// trees folder holds no tree.
///
/// # Errors
///
/// Returns every corpus error found: an unreadable index and a row that
/// does not parse into its closed type.
pub fn trees(corpus: &Path) -> Result<Trees, Vec<CorpusError>> {
    let folder = corpus.join(TREES);
    let index = folder.join(INDEX);
    let text = match fs::read_to_string(&index) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(vec![CorpusError::Read {
                path: index,
                source,
            }]);
        }
    };
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for (number, line) in text.lines().enumerate() {
        match serde_json::from_str(line) {
            Ok(row) => rows.push(row),
            Err(source) => errors.push(CorpusError::TreeRow {
                index: index.clone(),
                line: number + 1,
                source,
            }),
        }
    }
    if errors.is_empty() {
        Ok(Trees { folder, rows })
    } else {
        Err(errors)
    }
}
