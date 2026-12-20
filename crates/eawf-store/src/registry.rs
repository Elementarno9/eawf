//! The instance registry: `registry.json` in the hub home, the closed model
//! it is read through, its whole-file writer, and the `repo_id` that names
//! a repository on this machine.
//!
//! The hub's registry task is the only writer. A file that breaks the model
//! is refused naming its line and column and is never rewritten, so a hand
//! edit or a newer format survives until the operator moves it away.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{Repo, private_file_options};
use eawf_model::keys::ProjectCode;
use eawf_model::seal::UtcTimestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The only format this build reads and writes.
const FORMAT: u32 = 2;

/// The longest workspace title, in characters.
pub(crate) const TITLE_MAX: usize = 72;

/// The hex digits of a `repo_id`: the leading part of a sha256 digest.
const REPO_ID_HEX: usize = 16;

/// How long a rename that Windows refuses for an open handle is retried:
/// antivirus scanners and indexers open a new file for a moment.
const SHARING_RETRY: Duration = Duration::from_secs(2);

/// The first pause between two rename attempts; each later one doubles.
const FIRST_PAUSE: Duration = Duration::from_millis(10);

/// `ERROR_ACCESS_DENIED`, which Windows returns when the target is open
/// without delete sharing.
const ERROR_ACCESS_DENIED: i32 = 5;

/// `ERROR_SHARING_VIOLATION`, which Windows returns when either file is
/// open without the sharing the rename needs.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// The device names Windows reserves in every folder, with or without an
/// extension.
const RESERVED_NAMES: [&str; 30] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
];

/// The registry of one instance: every repository it owns and the
/// workspaces grouping them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, try_from = "Unchecked")]
pub struct Registry {
    pub format: Format,
    /// Each repository under its project code.
    pub repos: BTreeMap<String, RepoEntry>,
    /// Each workspace under its key.
    pub workspaces: BTreeMap<String, Workspace>,
}

/// The registry as parsed, before the checks that span fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unchecked {
    format: Format,
    repos: BTreeMap<String, RepoEntry>,
    workspaces: BTreeMap<String, Workspace>,
}

impl TryFrom<Unchecked> for Registry {
    type Error = String;

    /// Accepts the parsed file when every record sits under its own code
    /// or key, and every workspace has a short enough title and at least
    /// one member, sorted with no repeat.
    fn try_from(file: Unchecked) -> Result<Self, Self::Error> {
        for (code, entry) in &file.repos {
            if entry.code.as_str() != code {
                return Err(format!("repos.{code} holds code {}", entry.code));
            }
        }
        for (key, workspace) in &file.workspaces {
            if workspace.key.as_str() != key {
                return Err(format!("workspaces.{key} holds key {}", workspace.key));
            }
            if workspace.members.is_empty() {
                return Err(format!("workspaces.{key} has no member"));
            }
            let sorted = workspace
                .members
                .windows(2)
                .all(|pair| pair[0].as_str() < pair[1].as_str());
            if !sorted {
                return Err(format!(
                    "workspaces.{key}.members are not sorted without repeats"
                ));
            }
            if let Some(title) = &workspace.title
                && title.chars().count() > TITLE_MAX
            {
                return Err(format!(
                    "workspaces.{key}.title is longer than {TITLE_MAX} characters"
                ));
            }
        }
        Ok(Self {
            format: file.format,
            repos: file.repos,
            workspaces: file.workspaces,
        })
    }
}

/// The registry's `format`, which only this build's format satisfies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Format(u32);

impl Default for Format {
    fn default() -> Self {
        Self(FORMAT)
    }
}

impl TryFrom<u32> for Format {
    type Error = String;

    /// Accepts this build's format only.
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if value == FORMAT {
            Ok(Self(value))
        } else {
            Err(format!("format {value} is not {FORMAT}"))
        }
    }
}

impl From<Format> for u32 {
    fn from(format: Format) -> Self {
        format.0
    }
}

/// One registered repository. Every field is required, `null` included,
/// so a hand edit that drops one is refused rather than read as absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoEntry {
    /// Equals `project.code` in the repository's `.ea/config.toml`.
    pub code: ProjectCode,
    /// [`repo_id`] of the common directory, recomputed when the repository
    /// moves.
    pub repo_id: RepoId,
    /// The main checkout, or the folder of a tree outside git.
    pub main_root: PathBuf,
    /// Git's common directory; `None` for a tree outside git.
    #[serde(deserialize_with = "Option::deserialize")]
    pub common_dir: Option<PathBuf>,
    /// The workspace; `None` means the project code is the workspace key.
    #[serde(deserialize_with = "Option::deserialize")]
    pub workspace: Option<ProjectCode>,
    /// The first registration on this instance.
    pub registered_at: UtcTimestamp,
}

/// A named group of registered repositories, declared and never
/// discovered. Its key is the workspace segment of its members' URNs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub key: ProjectCode,
    /// Display only; at most 72 characters.
    #[serde(deserialize_with = "Option::deserialize")]
    pub title: Option<String>,
    /// The charter text the importer folds in from a group folder's
    /// Track; `None` for a workspace a verb made.
    #[serde(deserialize_with = "Option::deserialize")]
    pub charter: Option<String>,
    /// Project codes, sorted, at least one.
    pub members: Vec<ProjectCode>,
}

/// Why the registry file could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// The file breaks JSON or the closed model.
    #[error("{}: {reason} at {line}:{column}", path.display())]
    Parse {
        path: PathBuf,
        /// The line of the refusal, from 1.
        line: usize,
        /// The column of the refusal, from 1.
        column: usize,
        /// The parser's message.
        reason: String,
    },
    /// The file or its folder cannot be read or written.
    #[error("{}: {reason}", path.display())]
    Io {
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
}

impl RegistryError {
    fn io(path: &Path, error: &io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }
    }
}

impl Registry {
    /// Reads the registry at `path`; a missing file is an empty registry.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Parse`] naming line and column when the
    /// file is not JSON, holds an unknown field, lacks a field, carries
    /// another format or files a record under another code or key; and
    /// [`RegistryError::Io`] when it exists but cannot be read.
    pub fn read(path: &Path) -> Result<Self, RegistryError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(RegistryError::io(path, &error)),
        };
        serde_json::from_slice(&bytes).map_err(|error| RegistryError::Parse {
            path: path.to_path_buf(),
            line: error.line(),
            column: error.column(),
            reason: error.to_string(),
        })
    }

    /// Writes the registry to `path` whole, pretty-printed, by temporary
    /// file and rename, creating the missing folders.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Io`] when a folder or the file cannot be
    /// written; the temporary file is then removed and the old file stays.
    pub fn write(&self, path: &Path) -> Result<(), RegistryError> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|error| RegistryError::Io {
            path: path.to_path_buf(),
            reason: error.to_string(),
        })?;
        bytes.push(b'\n');
        replace_file(path, &bytes)
    }
}

/// Writes `bytes` to a temporary file beside `path`, syncs it and renames
/// it over `path`, then syncs the folder so the new entry lasts.
///
/// # Errors
///
/// Returns [`RegistryError::Io`] when a step fails; the temporary file is
/// then removed.
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), RegistryError> {
    let folder = path.parent().unwrap_or(path);
    fs::create_dir_all(folder).map_err(|error| RegistryError::io(folder, &error))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = folder.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| rename_retrying(&temporary, path));
    if let Err(error) = written {
        // The removal is best effort: the write's own error is the one to
        // report.
        let _ = fs::remove_file(&temporary);
        return Err(RegistryError::io(path, &error));
    }
    sync_folder(folder).map_err(|error| RegistryError::io(folder, &error))
}

/// Renames `from` over `to`, retrying on Windows while another process
/// holds either file open, for up to [`SHARING_RETRY`] with doubling pauses.
fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let start = Instant::now();
    let mut pause = FIRST_PAUSE;
    loop {
        match fs::rename(from, to) {
            Err(error) if held_open(&error) && start.elapsed() < SHARING_RETRY => {
                thread::sleep(pause);
                pause = pause.saturating_mul(2);
            }
            done => return done,
        }
    }
}

/// Whether `error` is Windows refusing a rename for an open handle.
fn held_open(error: &io::Error) -> bool {
    cfg!(windows)
        && matches!(
            error.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
        )
}

/// Syncs the folder `dir`, so the entry of a file renamed into it lasts.
#[cfg(unix)]
fn sync_folder(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Does nothing: std cannot open a folder for a sync on this platform.
#[cfg(not(unix))]
fn sync_folder(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// The machine identity of a repository: the first 16 hex digits of the
/// sha256 of its common directory's canonical form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoId(String);

impl RepoId {
    /// Hashes the bytes of a canonical form.
    fn of(canonical: &[u8]) -> Self {
        let hex: String = Sha256::digest(canonical)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(hex[..REPO_ID_HEX].to_owned())
    }

    /// Returns the 16 lowercase hex digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoId {
    type Error = String;

    /// Accepts exactly 16 lowercase hex digits.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let hex = value.len() == REPO_ID_HEX
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if hex {
            Ok(Self(value))
        } else {
            Err(format!("{value:?} is not 16 lowercase hex digits"))
        }
    }
}

impl FromStr for RepoId {
    type Err = String;

    /// Parses 16 lowercase hex digits.
    ///
    /// # Errors
    ///
    /// Returns the refusal text for any other string.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<RepoId> for String {
    fn from(id: RepoId) -> Self {
        id.0
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why no `repo_id` or canonical form could be made of a path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// The path cannot be resolved to its final form.
    #[error("{}: {reason}", path.display())]
    Io {
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// A component is a device name Windows reserves, so the path cannot
    /// name a folder.
    #[error("{path}: {component:?} is a reserved device name")]
    ReservedName {
        /// The path as given.
        path: String,
        /// The component, as spelled in the path.
        component: String,
    },
    /// The final path is not valid Unicode, so it has no canonical form.
    #[error("{}: not valid Unicode", path.display())]
    NotUnicode { path: PathBuf },
}

/// Returns the `repo_id` of the repository whose git common directory is
/// `common_dir`: the hash of its final path, on Windows of the canonical
/// form of that path, so every spelling of one folder gives one id.
///
/// The final path resolves links and junctions; on Windows it is the final
/// path of an open handle to the folder.
///
/// # Errors
///
/// Returns [`PathError::Io`] when `common_dir` cannot be resolved, and on
/// Windows [`PathError::ReservedName`] or [`PathError::NotUnicode`] when
/// the final path has no canonical form.
pub fn repo_id(common_dir: &Path) -> Result<RepoId, PathError> {
    let real = fs::canonicalize(common_dir).map_err(|error| PathError::Io {
        path: common_dir.to_path_buf(),
        reason: error.to_string(),
    })?;
    if cfg!(windows) {
        let text = real
            .to_str()
            .ok_or_else(|| PathError::NotUnicode { path: real.clone() })?;
        windows_repo_id(text)
    } else {
        Ok(RepoId::of(real.as_os_str().as_encoded_bytes()))
    }
}

/// Returns the `repo_id` of a Windows path: the hash of the UTF-8 bytes of
/// its [`canonical_windows_path`].
///
/// # Errors
///
/// Returns [`PathError::ReservedName`] as [`canonical_windows_path`] does.
pub fn windows_repo_id(path: &str) -> Result<RepoId, PathError> {
    canonical_windows_path(path).map(|canonical| RepoId::of(canonical.as_bytes()))
}

/// Returns the form Windows paths are compared in: the `\\?\` prefix
/// stripped and `\\?\UNC\` turned into `\\`, `\` as the only separator
/// with no repeat and no trailing one, and every character upper-cased by
/// the one-to-one mapping, so a letter whose upper case is two characters
/// keeps its spelling.
///
/// `path` is a final path, so it holds no `.` or `..` component. The
/// mapping is pure text and gives the same answer on every host.
///
/// # Errors
///
/// Returns [`PathError::ReservedName`] when a component is a reserved
/// device name such as `CON` or `nul.txt`, ignoring case and trailing
/// spaces.
pub fn canonical_windows_path(path: &str) -> Result<String, PathError> {
    let plain = Repo::without_verbatim_prefix(PathBuf::from(path));
    let text = plain.to_str().unwrap_or(path).replace('/', "\\");
    let (prefix, rest) = match text.strip_prefix("\\\\") {
        Some(rest) => ("\\\\", rest),
        None => ("", text.as_str()),
    };
    let mut components = Vec::new();
    for component in rest.split('\\').filter(|component| !component.is_empty()) {
        if reserved(component) {
            return Err(PathError::ReservedName {
                path: path.to_owned(),
                component: component.to_owned(),
            });
        }
        components.push(upper_case(component));
    }
    Ok(format!("{prefix}{}", components.join("\\")))
}

/// Whether `component` names a reserved device: its part before the first
/// dot, without trailing spaces, is one of the reserved names.
fn reserved(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    RESERVED_NAMES
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
}

/// Upper-cases each character whose upper case is one character.
fn upper_case(text: &str) -> String {
    text.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        })
        .collect()
}
