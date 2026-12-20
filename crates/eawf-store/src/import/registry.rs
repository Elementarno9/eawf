//! `eawf import --registry`: converts the 0.7 registry into this
//! instance's registry.
//!
//! The 0.7 file is read and never written; a copy of its bytes goes to the
//! hub home's archive. Each 0.7 entry and workspace yields one report row:
//! an existing 0.7 tree is registered under its generation document's
//! code, a folder outside git is folded into the workspace of its own key,
//! and every entry that cannot be registered is listed with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};

use eawf_layout::{Class, Repo};
use eawf_model::keys::ProjectCode;
use eawf_model::seal::UtcTimestamp;
use serde::Deserialize;

use super::git;
use super::legacy::read_tree;
use super::native;
use crate::registry::{
    Registry, RegistryError, RepoEntry, TITLE_MAX, Workspace, replace_file, repo_id,
};

/// The exit status `git` gives when the directory is in no repository.
const NOT_A_REPOSITORY: i32 = 128;

/// The only 0.7 registry version.
const LEGACY_VERSION: &str = "1";

/// What an import found and made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryImport {
    /// One row per 0.7 entry and workspace: entries in key order, then
    /// workspaces, then the folds of folders outside git.
    pub rows: Vec<ImportRow>,
    /// The registry after the import; written unless the run was dry.
    pub registry: Registry,
    /// Where the copy of the 0.7 file goes.
    pub archive: PathBuf,
}

/// One line of the import report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportRow {
    /// A 0.7 tree registered under its generation document's code.
    Registered {
        code: ProjectCode,
        main_root: PathBuf,
    },
    /// The code is already registered for the same repository; the entry
    /// is kept as it was.
    AlreadyRegistered { code: ProjectCode },
    /// The code is registered for another repository, one location per
    /// code per instance; nothing changes.
    CodeTaken {
        code: ProjectCode,
        /// Where the code is registered.
        registered_at: PathBuf,
    },
    /// The 0.7 key differs from the generation document's code; not
    /// registered.
    CodeDiffers {
        key: String,
        /// The generation document's code.
        code: String,
    },
    /// The path does not exist; not registered.
    Missing { key: String, path: PathBuf },
    /// The path is a linked worktree, whose state the main checkout lacks;
    /// refused.
    LinkedWorktree {
        key: String,
        path: PathBuf,
        /// The main checkout of the worktree's repository.
        main_checkout: PathBuf,
    },
    /// The path holds no 0.7 tree that can be registered.
    NotImported {
        key: String,
        path: PathBuf,
        /// Why, as found.
        reason: String,
    },
    /// A folder outside git: its title and its Track charter became the
    /// workspace's.
    Folded { key: String, workspace: ProjectCode },
    /// A folder outside git with no workspace of its key in the registry;
    /// nothing is kept of it.
    NotFolded { key: String },
    /// A 0.7 workspace kept with its members registered by this import.
    WorkspaceKept {
        key: String,
        /// Members not registered by this import or already in another
        /// kept workspace, sorted.
        left_out: Vec<String>,
    },
    /// A 0.7 workspace dropped.
    WorkspaceDropped {
        key: String,
        reason: DropReason,
        /// Members not registered by this import or already in another
        /// kept workspace, sorted.
        left_out: Vec<String>,
    },
}

/// Why a 0.7 workspace was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Its one member is the repository of its own key, whose workspace key
    /// is then its code, as its URNs carry.
    SingleMember,
    /// None of its members was registered by this import outside another
    /// kept workspace.
    NoMember,
}

impl fmt::Display for ImportRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered { code, main_root } => {
                write!(f, "{code}: registered at {}", main_root.display())
            }
            Self::AlreadyRegistered { code } => write!(f, "{code}: already registered"),
            Self::CodeTaken {
                code,
                registered_at,
            } => write!(
                f,
                "{code}: not registered; the code is registered at {}",
                registered_at.display()
            ),
            Self::CodeDiffers { key, code } => write!(
                f,
                "{key}: not registered; the repository's generation names project {code}"
            ),
            Self::Missing { key, path } => {
                write!(
                    f,
                    "{key}: not registered; {} does not exist",
                    path.display()
                )
            }
            Self::LinkedWorktree {
                key,
                path,
                main_checkout,
            } => write!(
                f,
                "{key}: refused; {} is a linked worktree; check out dev in its main checkout {} and import, or start the repository fresh with eawf init",
                path.display(),
                main_checkout.display()
            ),
            Self::NotImported { key, path, reason } => {
                write!(f, "{key}: not registered; {}: {reason}", path.display())
            }
            Self::Folded { key, workspace } => write!(
                f,
                "{key}: outside git; title and charter folded into workspace {workspace}"
            ),
            Self::NotFolded { key } => {
                write!(f, "{key}: outside git; no workspace {key} to fold into")
            }
            Self::WorkspaceKept { key, left_out } => {
                write!(f, "workspace {key}: kept{}", left_out_part(left_out))
            }
            Self::WorkspaceDropped {
                key,
                reason,
                left_out,
            } => {
                let why = match reason {
                    DropReason::SingleMember => "its one member is its own repository",
                    DropReason::NoMember => "no member registered by this import",
                };
                write!(
                    f,
                    "workspace {key}: dropped, {why}{}",
                    left_out_part(left_out)
                )
            }
        }
    }
}

fn left_out_part(left_out: &[String]) -> String {
    if left_out.is_empty() {
        String::new()
    } else {
        format!("; left out: {}", left_out.join(", "))
    }
}

/// Why the import stopped before it reported a row.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    /// The 0.7 file breaks its closed model.
    #[error("{}: {reason} at {line}:{column}", path.display())]
    Source {
        path: PathBuf,
        /// The line of the refusal, from 1.
        line: usize,
        /// The column of the refusal, from 1.
        column: usize,
        /// The parser's message.
        reason: String,
    },
    /// The 0.7 file cannot be read.
    #[error("{}: {reason}", path.display())]
    Io {
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// This instance's registry cannot be read, or the registry or the
    /// archive cannot be written.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

/// The 0.7 registry, `~/.eawf/registry.json`. Fields the import drops are
/// still named, so an unknown field is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRegistry {
    #[serde(rename = "version")]
    _version: LegacyVersion,
    #[serde(default, rename = "updated_at")]
    _updated_at: Option<String>,
    #[serde(default, rename = "active_code")]
    _active_code: Option<String>,
    #[serde(default)]
    repos: BTreeMap<String, LegacyRepo>,
    #[serde(default)]
    workspaces: BTreeMap<String, LegacyWorkspace>,
}

/// The 0.7 registry's `version`, which only `"1"` satisfies.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct LegacyVersion;

impl TryFrom<String> for LegacyVersion {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == LEGACY_VERSION {
            Ok(Self)
        } else {
            Err(format!("version {value:?} is not {LEGACY_VERSION:?}"))
        }
    }
}

/// One 0.7 entry under `repos`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRepo {
    #[serde(rename = "code")]
    _code: String,
    path: PathBuf,
    #[serde(default)]
    title: Option<String>,
    #[serde(default, rename = "last_seen")]
    _last_seen: Option<String>,
}

/// One 0.7 workspace under `workspaces`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyWorkspace {
    key: ProjectCode,
    #[serde(default)]
    title: Option<String>,
    member_project_codes: BTreeSet<String>,
    #[serde(rename = "home_project_code")]
    _home_project_code: String,
    #[serde(default, rename = "revision")]
    _revision: Option<u64>,
    #[serde(default, rename = "updated_at")]
    _updated_at: Option<String>,
}

/// A folder outside git, waiting for the workspace of its key.
struct Fold {
    key: String,
    title: Option<String>,
    charter: Option<String>,
}

/// Imports the 0.7 registry at `source` into the registry of the hub home
/// `hub_home`.
///
/// Each 0.7 entry whose path is a main checkout holding `.ea/config.yaml`
/// and a readable 0.7 tree is registered under its generation document's
/// code at `now`, unless its 0.7 key differs from that code or the code is
/// registered already. A folder outside git gives the workspace of its own
/// key its title and the charters of its Tracks, joined by a blank line.
/// A 0.7 workspace is kept with the members this import registered, and
/// dropped when that is only the repository of its own key or nobody; a
/// repository joins the first kept workspace by key. `active_code`,
/// `revision` and `last_seen` are dropped, and workspace keys are copied,
/// so the workspace segment of every URN stays as minted.
///
/// Unless `dry_run`, the bytes of `source` are copied to
/// `<hub home>/archive/<date of now>-registry-v1.json` and the registry is
/// written; a dry run writes nothing. `source` is never written.
///
/// # Errors
///
/// Returns [`ImportError::Io`] when `source` cannot be read,
/// [`ImportError::Source`] naming line and column when it breaks the 0.7
/// model, and [`ImportError::Registry`] when the hub home's registry
/// cannot be read, or the archive or the registry cannot be written.
pub fn import_registry(
    source: &Path,
    hub_home: &Path,
    now: &UtcTimestamp,
    dry_run: bool,
) -> Result<RegistryImport, ImportError> {
    let bytes = fs::read(source).map_err(|error| ImportError::Io {
        path: source.to_path_buf(),
        reason: error.to_string(),
    })?;
    let legacy: LegacyRegistry =
        serde_json::from_slice(&bytes).map_err(|error| ImportError::Source {
            path: source.to_path_buf(),
            line: error.line(),
            column: error.column(),
            reason: error.to_string(),
        })?;
    let target = hub_home.join("registry.json");
    let mut registry = Registry::read(&target)?;
    let mut rows = Vec::new();
    let mut registered = BTreeMap::new();
    let mut folds = Vec::new();
    for (key, entry) in &legacy.repos {
        match import_entry(key, entry, &registry, now) {
            Outcome::Register(new) => {
                rows.push(ImportRow::Registered {
                    code: new.code.clone(),
                    main_root: new.main_root.clone(),
                });
                registered.insert(key.clone(), new.code.clone());
                registry.repos.insert(key.clone(), new);
            }
            Outcome::Fold(fold) => folds.push(fold),
            Outcome::Row(row) => rows.push(row),
        }
    }
    let mut joined = BTreeSet::new();
    for (key, workspace) in &legacy.workspaces {
        rows.push(import_workspace(
            key,
            workspace,
            &registered,
            &mut joined,
            &mut registry,
        ));
    }
    for fold in folds {
        rows.push(match registry.workspaces.get_mut(&fold.key) {
            Some(workspace) => {
                if let Some(title) = &fold.title {
                    workspace.title = Some(short_title(title));
                }
                workspace.charter = fold.charter;
                ImportRow::Folded {
                    key: fold.key,
                    workspace: workspace.key.clone(),
                }
            }
            None => ImportRow::NotFolded { key: fold.key },
        });
    }
    let date = &now.as_str()[..10];
    let archive = hub_home
        .join("archive")
        .join(format!("{date}-registry-v1.json"));
    if !dry_run {
        replace_file(&archive, &bytes)?;
        registry.write(&target)?;
    }
    Ok(RegistryImport {
        rows,
        registry,
        archive,
    })
}

/// What one 0.7 entry becomes.
enum Outcome {
    Register(RepoEntry),
    Fold(Fold),
    Row(ImportRow),
}

/// Maps the 0.7 entry `key` against the registry as it stands.
fn import_entry(key: &str, entry: &LegacyRepo, registry: &Registry, now: &UtcTimestamp) -> Outcome {
    let path = &entry.path;
    let not_imported = |reason: String| {
        Outcome::Row(ImportRow::NotImported {
            key: key.to_owned(),
            path: path.clone(),
            reason,
        })
    };
    if !path.exists() {
        return Outcome::Row(ImportRow::Missing {
            key: key.to_owned(),
            path: path.clone(),
        });
    }
    let probe = match rev_parse(path) {
        Ok(probe) => probe,
        Err(reason) => return not_imported(reason),
    };
    let Some(probe) = probe else {
        return match read_charters(path) {
            Ok(charter) => Outcome::Fold(Fold {
                key: key.to_owned(),
                title: entry.title.clone(),
                charter,
            }),
            Err(reason) => not_imported(reason),
        };
    };
    if probe.bare {
        return not_imported("a bare repository".to_owned());
    }
    if probe.common_dir != probe.git_dir {
        let main_checkout = if probe
            .common_dir
            .file_name()
            .is_some_and(|name| name == ".git")
        {
            probe.common_dir.parent().unwrap_or(&probe.common_dir)
        } else {
            &probe.common_dir
        };
        return Outcome::Row(ImportRow::LinkedWorktree {
            key: key.to_owned(),
            path: path.clone(),
            main_checkout: main_checkout.to_path_buf(),
        });
    }
    if !path.join(native(Repo::LEGACY_CONFIG_REL)).is_file() {
        return not_imported(format!("no {}", Repo::LEGACY_CONFIG_REL));
    }
    let resolved = real_path(path).and_then(|main_root| {
        let common_dir = real_path(&probe.common_dir)?;
        let repo_id = repo_id(&probe.common_dir).map_err(|error| error.to_string())?;
        let tree = read_tree(&Repo {
            main_root: main_root.clone(),
            class: Class::Legacy07,
        })
        .map_err(|error| error.to_string())?;
        Ok((main_root, common_dir, repo_id, tree.project.code))
    });
    let (main_root, common_dir, repo_id, generation_code) = match resolved {
        Ok(found) => found,
        Err(reason) => return not_imported(reason),
    };
    if generation_code != key {
        return Outcome::Row(ImportRow::CodeDiffers {
            key: key.to_owned(),
            code: generation_code,
        });
    }
    let code: ProjectCode = match generation_code.parse() {
        Ok(code) => code,
        Err(error) => return not_imported(format!("{error}")),
    };
    match registry.repos.get(key) {
        Some(existing) if existing.repo_id == repo_id => {
            Outcome::Row(ImportRow::AlreadyRegistered { code })
        }
        Some(existing) => Outcome::Row(ImportRow::CodeTaken {
            code,
            registered_at: existing.main_root.clone(),
        }),
        None => Outcome::Register(RepoEntry {
            code,
            repo_id,
            main_root,
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: now.clone(),
        }),
    }
}

/// Maps the 0.7 workspace `key`: kept with the members this import
/// registered that no earlier kept workspace holds, unless that leaves
/// only its own repository or nobody.
fn import_workspace(
    key: &str,
    workspace: &LegacyWorkspace,
    registered: &BTreeMap<String, ProjectCode>,
    joined: &mut BTreeSet<String>,
    registry: &mut Registry,
) -> ImportRow {
    let new: Vec<&String> = workspace
        .member_project_codes
        .iter()
        .filter(|code| registered.contains_key(*code))
        .collect();
    let left_out = |kept: &[&String]| -> Vec<String> {
        workspace
            .member_project_codes
            .iter()
            .filter(|code| !kept.contains(code))
            .cloned()
            .collect()
    };
    if matches!(new.as_slice(), [only] if only.as_str() == key) {
        return ImportRow::WorkspaceDropped {
            key: key.to_owned(),
            reason: DropReason::SingleMember,
            left_out: left_out(&new),
        };
    }
    let members: Vec<&String> = new
        .into_iter()
        .filter(|code| !joined.contains(*code))
        .collect();
    if members.is_empty() {
        return ImportRow::WorkspaceDropped {
            key: key.to_owned(),
            reason: DropReason::NoMember,
            left_out: left_out(&members),
        };
    }
    let record = registry
        .workspaces
        .entry(key.to_owned())
        .or_insert_with(|| Workspace {
            key: workspace.key.clone(),
            title: workspace.title.as_deref().map(short_title),
            charter: None,
            members: Vec::new(),
        });
    for code in &members {
        if let Some(entry) = registry.repos.get_mut(*code) {
            entry.workspace = Some(workspace.key.clone());
        }
        joined.insert((*code).clone());
    }
    let mut all: Vec<ProjectCode> = record
        .members
        .drain(..)
        .chain(
            members
                .iter()
                .filter_map(|code| registered.get(*code).cloned()),
        )
        .collect();
    all.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    all.dedup();
    record.members = all;
    ImportRow::WorkspaceKept {
        key: key.to_owned(),
        left_out: left_out(&members),
    }
}

/// The charters of the Tracks of the 0.7 tree in the folder outside git
/// `path`, in key order and joined by a blank line; `None` with no Track.
fn read_charters(path: &Path) -> Result<Option<String>, String> {
    let main_root = real_path(path)?;
    let tree = read_tree(&Repo {
        main_root,
        class: Class::Legacy07,
    })
    .map_err(|error| error.to_string())?;
    let charters: Vec<&str> = tree
        .document
        .track
        .values()
        .map(|track| track.charter.as_str())
        .collect();
    Ok((!charters.is_empty()).then(|| charters.join("\n\n")))
}

/// Cuts `title` to the registry's longest title.
fn short_title(title: &str) -> String {
    title.chars().take(TITLE_MAX).collect()
}

/// The final path of `path`, without the Windows verbatim prefix git
/// refuses and never prints.
fn real_path(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path)
        .map(Repo::without_verbatim_prefix)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// The three lines of `git rev-parse --is-bare-repository
/// --path-format=absolute --git-common-dir --git-dir`.
struct RevParse {
    bare: bool,
    common_dir: PathBuf,
    git_dir: PathBuf,
}

/// Runs `git rev-parse` in `dir`; `None` when `dir` lies in no repository.
fn rev_parse(dir: &Path) -> Result<Option<RevParse>, String> {
    let output = git::run(
        dir,
        [
            "rev-parse",
            "--is-bare-repository",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
        ],
    )
    .map_err(|error| error.to_string())?;
    if output.status == Some(NOT_A_REPOSITORY) {
        return Ok(None);
    }
    let lines: Vec<&str> = output.stdout.lines().collect();
    match (output.status == Some(0), lines.as_slice()) {
        (true, [bare, common_dir, git_dir]) => Ok(Some(RevParse {
            bare: *bare == "true",
            common_dir: native_path(common_dir),
            git_dir: native_path(git_dir),
        })),
        _ => Err(format!("git rev-parse failed: {}", output.stderr.trim())),
    }
}

/// Rebuilds a path git printed with the platform separator: Git for
/// Windows prints `C:/repo`.
fn native_path(text: &str) -> PathBuf {
    PathBuf::from(text.replace('/', MAIN_SEPARATOR_STR))
}
