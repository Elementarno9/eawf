//! The store format: the formats a binary reads and writes, the highest
//! format a repository's store carries, and the refusals that keep a
//! binary from writing a store it cannot read.
//!
//! A format is written in three places: the `data.format` of every log
//! segment header, the `format` of every seal and the `schema_version`
//! `"<N>.0"` of the repository configuration file. The found format is the
//! highest of them all.

use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind};
use std::path::Path;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_layout::{Repo, RuntimeKind};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::keys::{MilestoneKey, ProjectCode, QuestionKey};
use eawf_model::seal::Seal;
use serde_json::Value;

use crate::error::{FormatRefusal, StoreError};
use crate::log::{STATE_FILE, run_files};
use crate::record::WriterInfo;

/// The formats a binary reads, from `read_min` up to `write`, and the one
/// it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatPolicy {
    /// The oldest format read.
    pub read_min: u32,
    /// The format written into every new segment header, and the newest
    /// format read.
    pub write: u32,
}

impl FormatPolicy {
    /// The policy this binary is built with.
    pub const BUILT: Self = Self {
        read_min: FORMAT_READ_MIN,
        write: FORMAT_WRITE,
    };
}

/// The operator's sealed `upgrade` answer to the store upgrade question,
/// without which [`crate::log::Log::upgrade`] raises no store's format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeApproval {
    /// The answered store upgrade question.
    pub question: QuestionKey,
}

/// What [`crate::log::Log::upgrade`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeOutcome {
    /// The store is already at the written format; nothing was written.
    Current {
        /// The repository.
        project: ProjectCode,
        /// The store's format.
        format: u32,
    },
    /// One `segment.open` line of format `to` was appended to the `state`
    /// stream and to the current month's `run` file.
    Upgraded {
        /// The repository.
        project: ProjectCode,
        /// The format found before the upgrade.
        from: u32,
        /// The format of the new segments.
        to: u32,
    },
}

impl fmt::Display for UpgradeOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Current { project, format } => {
                write!(f, "{project} is at format {format}; nothing to upgrade")
            }
            Self::Upgraded { project, from, to } => {
                write!(f, "{project} upgraded from format {from} to format {to}")
            }
        }
    }
}

/// The highest format a store carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) format: u32,
    /// The writer named by a segment header of `format`; `None` when only
    /// a seal or the configuration file carries it.
    pub(crate) writer: Option<WriterInfo>,
}

impl Found {
    /// Raises the found format to `format` when it is higher, and fills
    /// the writer from a header of the found format.
    fn raise(found: &mut Option<Self>, format: u32, writer: Option<WriterInfo>) {
        match found {
            Some(current) if current.format > format => {}
            Some(current) if current.format == format => {
                if current.writer.is_none() {
                    current.writer = writer;
                }
            }
            _ => *found = Some(Self { format, writer }),
        }
    }
}

/// What the format scan read from a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scan {
    /// The highest format; `None` for a store with no header, seal or
    /// configuration file.
    pub(crate) found: Option<Found>,
    /// The `segment.open` lines of `state.jsonl`, which name the `state`
    /// segments `1`, `2` and so on.
    pub(crate) state_segments: u64,
}

/// Reads the format of every segment header in `log_dir`, every seal and
/// the repository configuration file of `repo`.
///
/// Headers are read leniently, before recovery: only newline-terminated
/// lines whose `kind` is `segment.open` count, and only their
/// `data.format` and `data.writer` are read, so a header of a newer
/// format with fields this binary does not know still raises the found
/// format instead of failing the closed record shape.
///
/// # Errors
///
/// Returns [`StoreError::Seal`] for a seal that fails the closed seal
/// model, [`StoreError::Config`] for a configuration file that fails its
/// load, and [`StoreError::Io`] when a log file, the seal folder, a seal
/// or the configuration file cannot be read.
pub(crate) fn scan(repo: &Repo, log_dir: &Path) -> Result<Scan, StoreError> {
    let mut found = None;
    let state_segments = scan_headers(&log_dir.join(STATE_FILE), &mut found)?;
    for file in run_files(log_dir)? {
        scan_headers(&file.path, &mut found)?;
    }
    for format in seal_formats(repo)? {
        Found::raise(&mut found, format, None);
    }
    if let Some(format) = config_format(repo)? {
        Found::raise(&mut found, format, None);
    }
    Ok(Scan {
        found,
        state_segments,
    })
}

/// Refuses a store whose found format lies outside `policy`.
///
/// `this` names the running binary in the refusal.
///
/// # Errors
///
/// Returns [`StoreError::FormatNewer`] above `policy.write` and
/// [`StoreError::FormatOlder`] below `policy.read_min`.
pub(crate) fn check_readable(
    found: Option<&Found>,
    policy: FormatPolicy,
    project: &ProjectCode,
    this: &WriterInfo,
) -> Result<(), StoreError> {
    let Some(found) = found else {
        return Ok(());
    };
    if (policy.read_min..=policy.write).contains(&found.format) {
        return Ok(());
    }
    let refusal = Box::new(FormatRefusal {
        project: project.clone(),
        found: found.format,
        by: found.writer.clone(),
        this: this.clone(),
        reads_up_to: policy.write,
    });
    Err(if found.format > policy.write {
        StoreError::FormatNewer(refusal)
    } else {
        StoreError::FormatOlder(refusal)
    })
}

/// Refuses the store of `repo`, named `project`, when its found format
/// lies outside this binary's built policy. Only reads: it takes no lock
/// and cuts nothing, so a store served read-only, such as a shadow
/// import, is checked as a writer's recovery checks it.
///
/// `this` names the running binary in the refusal.
///
/// # Errors
///
/// Returns [`StoreError::FormatNewer`] or [`StoreError::FormatOlder`] for
/// a format outside the policy, and the errors of the format scan:
/// [`StoreError::Seal`], [`StoreError::Config`] and [`StoreError::Io`].
pub fn check_store(
    repo: &Repo,
    project: &ProjectCode,
    this: &WriterInfo,
) -> Result<(), StoreError> {
    let log_dir = repo
        .runtime(RuntimeKind::Log)
        .map_err(|e| StoreError::io(&repo.main_root, &e))?;
    let scan = scan(repo, &log_dir)?;
    check_readable(scan.found.as_ref(), FormatPolicy::BUILT, project, this)
}

/// Raises `found` by every header of the segment file at `path` and
/// returns the count of headers; an absent file has none.
fn scan_headers(path: &Path, found: &mut Option<Found>) -> Result<u64, StoreError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(StoreError::io(path, &e)),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut headers = 0;
    loop {
        line.clear();
        reader
            .read_until(b'\n', &mut line)
            .map_err(|e| StoreError::io(path, &e))?;
        // The end of the file, or a torn last line, which recovery cuts.
        let Some(line) = line.strip_suffix(b"\n") else {
            return Ok(headers);
        };
        // Most lines are no header; skip their JSON parse.
        if !line.windows(12).any(|window| window == b"segment.open") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value.get("kind").and_then(Value::as_str) != Some("segment.open") {
            continue;
        }
        headers += 1;
        let data = value.get("data");
        let Some(format) = data
            .and_then(|data| data.get("format"))
            .and_then(Value::as_u64)
            .and_then(|format| u32::try_from(format).ok())
        else {
            continue;
        };
        let writer = data
            .and_then(|data| data.get("writer"))
            .and_then(|writer| serde_json::from_value::<WriterInfo>(writer.clone()).ok());
        Found::raise(found, format, writer);
    }
}

/// Returns the `format` of every seal of `repo`.
fn seal_formats(repo: &Repo) -> Result<Vec<u32>, StoreError> {
    // Seals sit beside the Decisions file; a file is a seal when its path
    // is the seal path of the Milestone key it is named after.
    let Some(folder) = repo.decisions().parent().map(Path::to_path_buf) else {
        return Ok(Vec::new());
    };
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::io(&folder, &e)),
    };
    let mut formats = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| StoreError::io(&folder, &e))?.path();
        if !is_seal(repo, &path) {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|e| StoreError::io(&path, &e))?;
        let seal = Seal::parse(&text).map_err(|e| StoreError::Seal {
            path: path.clone(),
            reason: e.message,
        })?;
        formats.push(seal.format);
    }
    Ok(formats)
}

fn is_seal(repo: &Repo, path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<MilestoneKey>().ok())
            .is_some_and(|key| repo.seal(key.as_str()) == path)
}

/// Returns the store format `schema_version` declares in the repository
/// configuration file, or `None` when the file is absent.
fn config_format(repo: &Repo) -> Result<Option<u32>, StoreError> {
    let path = repo.config();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StoreError::io(&path, &e)),
    };
    let label = relative_label(repo, &path);
    let inputs = LayerInputs {
        repository: Some(LayerText {
            file: &label,
            text: &text,
        }),
        ..LayerInputs::default()
    };
    let layers = load::layers(&CATALOGUE, &inputs).map_err(|error| StoreError::Config { error })?;
    Ok(layers
        .repository
        .map(|file| load::store_format(&file.model)))
}

/// Names `path` relative to the repository root, as configuration
/// refusals name their file.
fn relative_label(repo: &Repo, path: &Path) -> String {
    path.strip_prefix(&repo.main_root)
        .unwrap_or(path)
        .display()
        .to_string()
}
