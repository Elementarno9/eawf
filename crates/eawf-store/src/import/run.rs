//! Runs the import steps in order: refuses a start its preconditions rule
//! out, resolves the generation of each tree read, converts the tree into
//! the `state` stream, the seals and the Decision file, writes the last
//! release and the configuration, and runs the leak gate, journaling every
//! step and keeping this import's receipt element.
//!
//! A converting or merging import writes into the repository and resumes
//! after the last step its journal rows mark done. A shadow import builds
//! into the hub home's scratch folder, opening its source read-only, and
//! replaces the project's shadow folder whole once the leak gate passes. A
//! dry run builds into a scratch folder of its own, lists what each step
//! wrote there and each lease worktree step 6 would settle, and deletes it,
//! so neither tree is written.
//!
//! The git-side steps run only when the import writes the repository:
//! step 6 settles the lease worktrees, step 7 archives the untracked 0.7
//! files, step 8 removes the committed 0.7 paths from the index, step 10
//! rewrites the managed `.gitignore` and `.gitattributes` blocks, and step
//! 11 stages the result, which the importer never commits. A merge runs
//! neither step 6 nor 7, which write the 0.7 tree, nor step 10, whose
//! blocks a managed tree holds.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_layout::{
    Class, CommittedWriter, DiscoverError, Env, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, Instance,
    LocalKind, PathClass, Repo, RuntimeFile, RuntimeKind, classify,
};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{KeyError, ProjectCode};
use eawf_model::seal::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::config::{ConfigError, ConfigImport, import_config, merge_config};
use super::convert::{Collision, Conversion, ConvertError, Counterpart, prepare};
use super::git;
use super::journal::{Journal, JournalError, JournalRow, Status, Step, now};
use super::legacy::{LegacyError, LegacyTree, opt_in_path, read_tree};
use super::receipt::{
    self, Destination, Mode, RECEIPT_FORMAT, Receipt, ReceiptError, ReceiptFile, SourceTree,
    Staged, slash,
};
use super::scrub::scrub_text;
use super::shadow::{ShadowFolders, fresh_folder, remove_folder};
use super::worktrees::{self, Lease};
use super::{bare, native};
use crate::committed::{self, Tiers};
use crate::error::StoreError;
use crate::log::{Log, sha256_hex};
use crate::record::{Body, Kind, Payload, Record, WriterInfo};

/// The usage error of `--from` together with `--shadow`.
const FROM_AND_SHADOW: &str = "--from and --shadow exclude each other";

/// The usage error of a `--from` tree in the repository itself.
const FROM_IS_REPO: &str = "--from names the repository being imported";

/// The branches an import never runs on.
const PROTECTED_BRANCHES: [&str; 3] = ["main", "master", "dev"];

/// The bridge client: an eawf plugin of the 0.7 line older than this
/// refuses the import.
const BRIDGE: (u64, u64) = (7, 4);

/// The hex digits of the key a 0.7 daemon's runtime folder is named by.
const DAEMON_KEY_HEX: usize = 16;

/// The name of a user configuration file that never exists: step 9
/// converts the repository files only, and the user file belongs to the
/// configuration-only import.
const NO_USER_FILE: &str = "user-config-not-imported.yaml";

/// The length of the `YYYY-MM-DD` date that names a tidy's archive folder.
const DATE_LEN: usize = 10;

/// What one `eawf import` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The repository the import writes; under `shadow`, the tree it reads.
    pub repo: PathBuf,
    /// The main checkout of a second, 0.7 tree that is read and never
    /// written.
    pub from: Option<PathBuf>,
    /// Builds the shadow import of `repo` instead of writing it.
    pub shadow: bool,
    /// Lists every action and writes nothing.
    pub dry_run: bool,
    /// Runs although an eawf plugin older than 0.7.4 is installed.
    pub allow_old_clients: bool,
    /// The selected instance's hub home, which holds the shadow and scratch
    /// folders.
    pub hub_home: PathBuf,
}

/// What an import did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The repository is managed and no `--from` tree was given: nothing
    /// to do.
    AlreadyMigrated,
    /// The import ran; this is its receipt element.
    Imported(Box<Receipt>),
    /// The dry run: one row per action, nothing written.
    Planned(Vec<Action>),
}

/// One action of a dry run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// The step that takes it.
    pub step: Step,
    /// What it does to its target.
    pub action: ActionKind,
    /// What it reads, relative to the tree read, with `/` separators; for
    /// a lease, its worktree.
    pub from: String,
    /// What it writes, relative to the output, with `/` separators; for a
    /// moved lease, its new worktree, and empty for a removed or pruned one.
    pub to: String,
    /// The bytes it writes; 0 for a lease.
    pub bytes: u64,
    /// The lease worktree it settles; `None` for a file.
    pub lease: Option<LeaseFacts>,
}

/// What a dry run shows of a lease worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseFacts {
    /// The branch checked out in it; `None` on a detached head.
    pub branch: Option<String>,
    /// Its staged, unstaged and untracked entries.
    pub uncommitted: usize,
}

/// What an action does to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Writes a new file.
    Write,
    /// Appends to a file.
    Append,
    /// Moves a quarantined lease worktree under `.ea/worktrees/`, keeping
    /// its branch and its uncommitted work.
    Move,
    /// Removes a lease worktree that holds nothing, and its branch.
    Remove,
    /// Drops the record of a lease worktree whose folder is gone, keeping
    /// its branch.
    Prune,
}

/// Why an import stopped.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The command line asks for something the import cannot do; nothing
    /// was written.
    #[error("{0}")]
    Usage(String),
    /// The repository or a source tree is a linked worktree.
    #[error(
        "linked_worktree: {} is a linked worktree; run eawf import in its main checkout",
        path.display()
    )]
    LinkedWorktree {
        /// The directory named.
        path: PathBuf,
    },
    /// The repository is on a protected branch.
    #[error(
        "protected_branch: eawf import does not run on {branch}; switch to a branch of its own"
    )]
    ProtectedBranch {
        /// The branch checked out.
        branch: String,
    },
    /// Tracked files under `.ea/` have staged or unstaged changes.
    #[error(
        "the tree has changes under {ea}; commit or discard them first: {}",
        paths.join(", "),
        ea = Repo::EA_DIR_REL
    )]
    DirtyTree {
        /// Each changed path, as git names it.
        paths: Vec<String>,
    },
    /// A 0.7 daemon or a 0.1.0 hub is bound to the repository or a source.
    #[error("hub_running: {reason}")]
    HubRunning {
        /// What is bound where, and how to release it.
        reason: String,
    },
    /// An eawf plugin older than 0.7.4 is installed.
    #[error(
        "old_client: eawf plugin {version} is installed in {}; update it to 0.7.4 or pass --allow-old-clients",
        dir.display()
    )]
    OldClient {
        /// The plugin's version folder.
        version: String,
        /// The plugin cache folder.
        dir: PathBuf,
    },
    /// The repository is an eawf 0.6 tree.
    #[error("unsupported eawf 0.6 tree; migrate with eawf 0.7 first: {}", path.display())]
    Legacy06 {
        /// Its main checkout.
        path: PathBuf,
    },
    /// The repository holds no eawf tree.
    #[error("not an eawf repository: {}", path.display())]
    NotManaged {
        /// Its main checkout.
        path: PathBuf,
    },
    /// The leak gate found personal data in a committed file.
    #[error("leak gate: {} findings: {}", findings.len(), findings.join(", "))]
    Leak {
        /// Each finding as `<path>:<line>`, relative to the output.
        findings: Vec<String>,
    },
    /// git could not be run, or the build is broken.
    #[error("{detail}")]
    Internal {
        /// What went wrong.
        detail: String,
    },
    /// A 0.7 tree could not be read.
    #[error(transparent)]
    Legacy(#[from] LegacyError),
    /// A tree could not be converted.
    #[error(transparent)]
    Convert(#[from] ConvertError),
    /// The configuration could not be converted.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A store file could not be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The journal could not be read or written.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The receipt could not be read.
    #[error(transparent)]
    Receipt(#[from] ReceiptError),
}

impl ImportError {
    /// Returns the refusal code this error carries; `None` for a leak
    /// finding and an internal failure, which stop a step with exit 5 and
    /// have no code of their own.
    #[must_use]
    pub const fn code(&self) -> Option<ErrorCode> {
        Some(match self {
            Self::Usage(_) | Self::NotManaged { .. } => ErrorCode::UsageError,
            Self::LinkedWorktree { .. } => ErrorCode::LinkedWorktree,
            Self::ProtectedBranch { .. } => ErrorCode::ProtectedBranch,
            Self::HubRunning { .. } => ErrorCode::HubRunning,
            Self::OldClient { .. } => ErrorCode::OldClient,
            // The code set has no dirty-tree or 0.6-tree code; both are a
            // tree that fails the import's input rules.
            Self::DirtyTree { .. } | Self::Legacy06 { .. } => ErrorCode::SchemaValidationFailed,
            Self::Legacy(error) => error.code(),
            Self::Convert(error) => error.code(),
            Self::Config(error) => match error {
                ConfigError::Yaml(error) => error.code(),
                ConfigError::Load(error) => error.code(),
                ConfigError::Store(error) => error.code(),
                ConfigError::BranchOverrides { .. } | ConfigError::Io { .. } => {
                    ErrorCode::SchemaValidationFailed
                }
            },
            Self::Store(error) => error.code(),
            Self::Journal(_) | Self::Receipt(_) => ErrorCode::SchemaValidationFailed,
            Self::Leak { .. } | Self::Internal { .. } => return None,
        })
    }

    /// Returns the status the process exits with: the exit of its code, or
    /// 5 when a step failed without one.
    #[must_use]
    pub fn exit(&self) -> ExitCode {
        self.code()
            .and_then(ErrorCode::exit)
            .unwrap_or(ExitCode::InternalError)
    }
}

/// Runs one import as `options` asks.
///
/// The machine-wide inputs are read once, here: the Claude plugin cache
/// under `CLAUDE_CONFIG_DIR`, else `~/.claude`; the runtime folder of 0.7
/// daemons under `XDG_RUNTIME_DIR/eawfd` on Linux, else `~/.eawfd`, as
/// 0.7.4 places it; and the instance `EAWF_INSTANCE` names, `default`
/// when unset, which the log's segment headers carry.
///
/// # Errors
///
/// A usage error, exit 1, before anything is written: `--from` with
/// `--shadow`, a `--from` tree that is the repository itself or not a 0.7
/// tree, a source without `.ea/config.yaml`, a converting or merging
/// import outside a git repository. Step 0 refusals, before
/// anything is written: [`ImportError::LinkedWorktree`],
/// [`ImportError::ProtectedBranch`], [`ImportError::DirtyTree`],
/// [`ImportError::HubRunning`] and [`ImportError::OldClient`]. Step 1:
/// [`ImportError::Legacy06`] and [`ImportError::NotManaged`]. Step 2:
/// [`ImportError::Legacy`], `generation_mismatch` among them. Later steps
/// journal a failed row and return the step's error;
/// [`ImportError::Leak`] stops step 11, and a shadow import then leaves the
/// previous shadow folder as it was.
pub fn run(options: &Options) -> Result<Outcome, ImportError> {
    execute(options, &Host::from_process()?)
}

/// The machine-wide inputs of an import.
struct Host {
    /// The Claude configuration folder; `None` without a home folder.
    claude_dir: Option<PathBuf>,
    /// The folder 0.7 daemons keep their per-tree runtime folders in;
    /// `None` without a home folder.
    daemon_base: Option<PathBuf>,
    /// The writer the log's segment headers name.
    writer: WriterInfo,
}

impl Host {
    fn from_process() -> Result<Self, ImportError> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = std::env::home_dir();
        let claude_dir = var("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".claude")));
        let runtime = if cfg!(target_os = "linux") {
            var("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join("eawfd"))
        } else {
            None
        };
        let daemon_base = runtime.or_else(|| home.as_ref().map(|home| home.join(".eawfd")));
        let instance = var("EAWF_INSTANCE").map_or_else(
            || "default".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let instance = Instance::parse(&instance)
            .map_err(|error| ImportError::Usage(format!("EAWF_INSTANCE: {error}")))?;
        let version = env!("CARGO_PKG_VERSION")
            .parse::<Version>()
            .map_err(|error| ImportError::Internal {
                detail: error.to_string(),
            })?;
        Ok(Self {
            claude_dir,
            daemon_base,
            writer: WriterInfo { version, instance },
        })
    }
}

/// A tree named on the command line, found from any directory of it.
struct Located {
    /// The directory named.
    path: PathBuf,
    /// Its main checkout.
    main_root: PathBuf,
    /// The class of its `.ea/`; `None` when it holds no eawf tree.
    class: Option<Class>,
}

impl Located {
    fn class_name(&self) -> String {
        self.class
            .map_or_else(|| "NotManaged".to_owned(), |class| format!("{class:?}"))
    }
}

fn execute(options: &Options, host: &Host) -> Result<Outcome, ImportError> {
    if options.from.is_some() && options.shadow {
        return Err(ImportError::Usage(FROM_AND_SHADOW.to_owned()));
    }
    let repo = locate(&options.repo)?;
    let from = options.from.as_deref().map(locate).transpose()?;
    if let Some(from) = &from {
        if from.main_root == repo.main_root {
            return Err(ImportError::Usage(FROM_IS_REPO.to_owned()));
        }
        if from.class != Some(Class::Legacy07) {
            return Err(ImportError::Usage(format!(
                "--from needs a 0.7 tree: {} is {}",
                from.path.display(),
                from.class_name()
            )));
        }
    }
    // A convert that stopped after step 8 left a managed tree; its journal
    // resumes it at its next step.
    let unfinished = match (repo.class, options.shadow) {
        (Some(Class::Managed), false) => unfinished_convert(&repo.main_root)?,
        _ => None,
    };
    // A managed repository with nothing to merge or resume is done before
    // step 0: its hub owns it again after the import, and nothing is
    // written.
    let mode = match (repo.class, from.is_some(), options.shadow) {
        (Some(Class::Managed), _, false) if unfinished.is_some() => Mode::Convert,
        (Some(Class::Legacy06), _, _) => {
            return Err(ImportError::Legacy06 {
                path: repo.main_root,
            });
        }
        (Some(Class::Legacy07), _, true) => Mode::Shadow,
        (_, _, true) => {
            return Err(ImportError::Usage(format!(
                "--shadow needs a 0.7 tree: {} is {}",
                repo.path.display(),
                repo.class_name()
            )));
        }
        (Some(Class::Managed), false, false) => return Ok(Outcome::AlreadyMigrated),
        (Some(Class::Managed), true, false) => Mode::Merge,
        (Some(Class::Legacy07), _, false) => Mode::Convert,
        (None, _, false) => {
            return Err(ImportError::NotManaged {
                path: repo.main_root,
            });
        }
    };
    preconditions(
        options,
        host,
        mode,
        &repo,
        from.as_ref(),
        unfinished.is_some(),
    )?;

    let repository = Repo {
        main_root: repo.main_root,
        class: if mode == Mode::Merge || unfinished.is_some() {
            Class::Managed
        } else {
            Class::Legacy07
        },
    };
    let own_tree = || match &unfinished {
        Some((import, _)) => committed_tree(&repository, import),
        None => Ok(read_tree(&repository)?),
    };
    let from = from.map(|from| Repo {
        main_root: from.main_root,
        class: Class::Legacy07,
    });
    let (tree, source_root, source_label, hand_over) = match &from {
        Some(from) if mode == Mode::Merge => (
            read_tree(from)?,
            from.main_root.clone(),
            SourceTree::From,
            None,
        ),
        Some(from) => (
            own_tree()?,
            repository.main_root.clone(),
            SourceTree::Repo,
            Some((read_tree(from)?, from.main_root.clone())),
        ),
        None => (
            own_tree()?,
            repository.main_root.clone(),
            SourceTree::Repo,
            None,
        ),
    };
    // A merge keeps the repository's own configuration file, and a resumed
    // convert past step 9 has removed it.
    let converted_config = unfinished
        .as_ref()
        .is_some_and(|(_, done)| *done >= Step::Config);
    if mode != Mode::Merge
        && !converted_config
        && !source_root.join(native(Repo::LEGACY_CONFIG_REL)).is_file()
    {
        return Err(ImportError::Usage(format!(
            "{}: {} is missing; step 9 converts it into {}",
            source_root.display(),
            Repo::LEGACY_CONFIG_REL,
            Repo::CONFIG_REL
        )));
    }
    // The code names the shadow folder, so it is checked before any path
    // is built from it.
    let code: ProjectCode =
        tree.project
            .code
            .parse()
            .map_err(|error: KeyError| ConvertError::Unconvertible {
                subject: "project".to_owned(),
                reason: error.to_string(),
            })?;
    let project = if mode == Mode::Merge {
        repository_code(&repository)?
    } else {
        code.clone()
    };

    let shadow =
        (mode == Mode::Shadow).then(|| ShadowFolders::new(&options.hub_home, code.as_str()));
    let output = if options.dry_run {
        let dir = options
            .hub_home
            .join("scratch")
            .join(format!("dry-run-{code}"));
        fresh_folder(&dir)?;
        let output = Repo {
            main_root: dir,
            class: Class::Managed,
        };
        if mode != Mode::Shadow {
            seed(&repository, &output)?;
        }
        output
    } else if let Some(folders) = &shadow {
        fresh_folder(&folders.build)?;
        Repo {
            main_root: folders.build.clone(),
            class: Class::Managed,
        }
    } else {
        repository.clone()
    };

    let id = tree.generation.id.clone();
    let from_generation = match mode {
        Mode::Merge => Some(id.clone()),
        Mode::Convert | Mode::Shadow => hand_over
            .as_ref()
            .map(|(from, _)| from.generation.id.clone()),
    };
    let (journal, receipts) = if options.dry_run {
        (
            None,
            ReceiptFile {
                format: RECEIPT_FORMAT,
                imports: Vec::new(),
            },
        )
    } else {
        (
            Some(Journal::open(&output, &id)?),
            ReceiptFile::read(&output)?,
        )
    };
    let receipt = receipts.element(&id).cloned().unwrap_or_else(|| Receipt {
        import: id,
        mode,
        from_generation,
        sources: Vec::new(),
        counts: BTreeMap::new(),
        aliases: 0,
        staged: Vec::new(),
        committed_bytes: 0,
        at: None,
    });
    let resume_after = journal.as_ref().and_then(Journal::last_done);
    let mut import = Import {
        host,
        mode,
        dry_run: options.dry_run,
        resume_after,
        tree,
        source_root,
        source_label,
        hand_over,
        repository,
        output,
        project,
        journal,
        receipts,
        receipt,
        conversion: None,
        actions: Vec::new(),
    };
    let steps = import.steps();
    if options.dry_run {
        remove_folder(&import.output.main_root)?;
        steps?;
        return Ok(Outcome::Planned(import.actions));
    }
    steps?;
    if let Some(folders) = shadow {
        // The shadow holds no lock file: no hub takes the writer lock of a
        // shadow, and the log released it when the writer stopped.
        let lock = import
            .output
            .runtime_file(RuntimeFile::WriterLock)
            .map_err(|error| StoreError::io(&import.output.main_root, &error))?;
        match fs::remove_file(&lock) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(StoreError::io(&lock, &error).into()),
        }
        folders.publish()?;
    }
    Ok(Outcome::Imported(Box::new(import.receipt)))
}

/// Finds the main checkout of `path` and its class, refusing a linked
/// worktree.
fn locate(path: &Path) -> Result<Located, ImportError> {
    // Naming the directory as the root makes discovery refuse a linked
    // worktree instead of walking from it to its main checkout.
    let named: Env = [("EAWF_ROOT", path.as_os_str())].into_iter().collect();
    if let Err(DiscoverError::LinkedWorktree { dir }) = Repo::discover(path, &named) {
        return Err(ImportError::LinkedWorktree { path: dir });
    }
    match Repo::discover(path, &Env::default()) {
        Ok(repo) => Ok(Located {
            path: path.to_path_buf(),
            main_root: repo.main_root,
            class: Some(repo.class),
        }),
        Err(DiscoverError::NotManaged { main_root }) => Ok(Located {
            path: path.to_path_buf(),
            main_root,
            class: None,
        }),
        Err(error) => Err(ImportError::Usage(error.to_string())),
    }
}

/// Step 0. A shadow import checks only its source's daemon and the old
/// client: the source is never written, so its branch, changes and hub do
/// not matter. A resumed convert past step 8 skips the change check, as
/// the removals step 8 staged are its own.
fn preconditions(
    options: &Options,
    host: &Host,
    mode: Mode,
    repo: &Located,
    from: Option<&Located>,
    resumes_managed: bool,
) -> Result<(), ImportError> {
    if mode != Mode::Shadow {
        // Steps 6 to 11 run git, and step 11 stages the result.
        if git::run(&repo.main_root, ["rev-parse", "--is-inside-work-tree"])?.status != Some(0) {
            return Err(ImportError::Usage(format!(
                "eawf import stages its result in git: {} is not in a git repository",
                repo.path.display()
            )));
        }
        if let Some(branch) = current_branch(&repo.main_root)?
            && PROTECTED_BRANCHES.contains(&branch.as_str())
        {
            return Err(ImportError::ProtectedBranch { branch });
        }
        if !resumes_managed {
            let paths = changed_ea_paths(&repo.main_root)?;
            if !paths.is_empty() {
                return Err(ImportError::DirtyTree { paths });
            }
        }
        hub_bound(&repo.main_root)?;
    }
    daemon_bound(host, &repo.main_root)?;
    if let Some(from) = from {
        daemon_bound(host, &from.main_root)?;
    }
    if !options.allow_old_clients {
        old_client(host)?;
    }
    Ok(())
}

/// The branch checked out at `root`; `None` on a detached head, where no
/// branch can be protected.
fn current_branch(root: &Path) -> Result<Option<String>, ImportError> {
    let output = git::run(root, ["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    match (output.status, output.stdout) {
        (Some(0), stdout) => Ok(Some(stdout.trim().to_owned())),
        (Some(1), _) => Ok(None),
        (status, _) => Err(ImportError::Internal {
            detail: format!("git symbolic-ref HEAD failed with {status:?}"),
        }),
    }
}

/// The tracked paths under `.ea/` with staged or unstaged changes.
fn changed_ea_paths(root: &Path) -> Result<Vec<String>, ImportError> {
    let output = git::run(
        root,
        [
            "status",
            "--porcelain=v1",
            "--untracked-files=no",
            "--",
            Repo::EA_DIR_REL,
        ],
    )?;
    match (output.status, output.stdout) {
        (Some(0), stdout) => Ok(stdout
            .lines()
            .filter_map(|line| line.get(3..))
            .map(str::to_owned)
            .collect()),
        (status, _) => Err(ImportError::Internal {
            detail: format!("git status failed with {status:?}"),
        }),
    }
}

/// Refuses a repository a 0.1.0 hub owns: its `owner.json` exists or a
/// process holds its `writer.lock`. The runtime folder is probed by its
/// path, because asking the layout for it would create it.
fn hub_bound(root: &Path) -> Result<(), ImportError> {
    let runtime = root.join(native(Repo::RUNTIME_DIR_REL));
    let release = "run eawf repo remove for this repository in the instance that owns it, then eawf import, then eawf repo add .";
    let owner = runtime.join("owner.json");
    if owner.exists() {
        return Err(ImportError::HubRunning {
            reason: format!(
                "{} is owned by a 0.1.0 hub ({} exists); {release}",
                root.display(),
                owner.display()
            ),
        });
    }
    if lock_held(&runtime.join("writer.lock"))? {
        return Err(ImportError::HubRunning {
            reason: format!(
                "a 0.1.0 hub holds the writer lock of {}; {release}",
                root.display()
            ),
        });
    }
    Ok(())
}

/// Refuses a tree a 0.7 daemon is bound to. 0.7.4 keeps one runtime folder
/// per tree, named by the first 16 hex digits of the sha256 of the resolved
/// path of the tree's `.ea/state.json`, and its daemon holds the lock on
/// `eawfd.lock` there for its whole life.
fn daemon_bound(host: &Host, root: &Path) -> Result<(), ImportError> {
    let Some(base) = &host.daemon_base else {
        return Ok(());
    };
    let ea = root.join(native(Repo::EA_DIR_REL));
    let resolved = fs::canonicalize(&ea)
        .map(Repo::without_verbatim_prefix)
        .map_err(|error| StoreError::io(&ea, &error))?;
    let key = sha256_hex(resolved.join("state.json").to_string_lossy().as_bytes());
    let lock = base
        .join("trees")
        .join(&key[..DAEMON_KEY_HEX])
        .join("eawfd.lock");
    if lock_held(&lock)? {
        return Err(ImportError::HubRunning {
            reason: format!(
                "a 0.7 daemon is bound to {}; stop it there with eawf daemon stop",
                root.display()
            ),
        });
    }
    Ok(())
}

/// Whether another open file holds the lock on `path`; an absent file is
/// not held. The file is opened read-only and only probed with a shared
/// lock, which is released at once.
fn lock_held(path: &Path) -> Result<bool, ImportError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(StoreError::io(path, &error).into()),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(StoreError::io(path, &error).into()),
    }
}

/// Refuses an eawf plugin of the 0.7 line older than 0.7.4 in the Claude
/// plugin cache, whose folders are named by version.
fn old_client(host: &Host) -> Result<(), ImportError> {
    let Some(claude) = &host.claude_dir else {
        return Ok(());
    };
    let dir = claude
        .join("plugins")
        .join("cache")
        .join("eawf")
        .join("eawf");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(StoreError::io(&dir, &error).into()),
    };
    let mut old = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|error| StoreError::io(&dir, &error))?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if older_than_bridge(&name) {
            old.push(name);
        }
    }
    old.sort();
    match old.into_iter().next() {
        Some(version) => Err(ImportError::OldClient { version, dir }),
        None => Ok(()),
    }
}

/// Whether the plugin version `name` is of the 0.7 line and older than
/// 0.7.4: `0.<minor>.<patch>` with a minor from 2, below 0.7.4 or a
/// pre-release of it such as `0.7.4rc1`. The 0.1 versions are the plugin
/// of this line, which shares the plugin's name.
fn older_than_bridge(name: &str) -> bool {
    let mut parts = name.splitn(3, '.');
    let (Some(major), Some(minor), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (patch, suffix) = rest.split_at(digits);
    let (Ok(major), Ok(minor), Ok(patch)) = (
        major.parse::<u64>(),
        minor.parse::<u64>(),
        patch.parse::<u64>(),
    ) else {
        return false;
    };
    if major != 0 || minor < 2 {
        return false;
    }
    match (minor, patch).cmp(&BRIDGE) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => {
            !suffix.is_empty() && !suffix.starts_with('+') && !suffix.contains("post")
        }
    }
}

/// The project code of a managed repository's `.ea/config.toml`, which a
/// merge's records carry.
fn repository_code(repo: &Repo) -> Result<ProjectCode, ImportError> {
    let path = repo.config();
    let text = fs::read_to_string(&path).map_err(|error| StoreError::io(&path, &error))?;
    let inputs = LayerInputs {
        repository: Some(LayerText {
            file: Repo::CONFIG_REL,
            text: &text,
        }),
        ..LayerInputs::default()
    };
    let layers = load::layers(&CATALOGUE, &inputs).map_err(|error| StoreError::Config { error })?;
    match layers.repository {
        Some(file) => Ok(file.model.project.code),
        None => Err(ImportError::Internal {
            detail: format!("{}: loaded without its repository layer", path.display()),
        }),
    }
}

/// The converting import the journal of the managed repository at `root`
/// leaves unfinished: the generation id and the last step its rows mark
/// done, of the last import whose receipt element converts and whose rows
/// never mark step 11 done. `None` when every import finished.
fn unfinished_convert(root: &Path) -> Result<Option<(String, Step)>, ImportError> {
    let path = root.join(Journal::relative_path());
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::io(&path, &error).into()),
    };
    // Each import with a done row, by its last done step, in the order
    // of their last rows.
    let mut imports: Vec<(String, Step)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let row: JournalRow = serde_json::from_str(line).map_err(|error| JournalError::Row {
            path: path.clone(),
            line: index + 1,
            reason: error.to_string(),
        })?;
        let done = imports
            .iter()
            .position(|(import, _)| *import == row.import)
            .map(|at| imports.remove(at).1);
        let done = if row.status == Status::Done {
            Some(row.step)
        } else {
            done
        };
        if let Some(done) = done {
            imports.push((row.import, done));
        }
    }
    let receipts = ReceiptFile::read(&Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    })?;
    Ok(imports.into_iter().rev().find(|(import, done)| {
        *done != Step::Gate
            && receipts
                .element(import)
                .is_some_and(|element| element.mode == Mode::Convert)
    }))
}

/// The 0.7 tree the unfinished import `import` read, rebuilt from `HEAD`
/// in the import folder: its step 8 removed the committed 0.7 paths from
/// the working tree, and step 0 found them as `HEAD` holds them.
fn committed_tree(repository: &Repo, import: &str) -> Result<LegacyTree, ImportError> {
    let root = &repository.main_root;
    let folder = repository
        .runtime(RuntimeKind::Import)
        .map_err(|error| StoreError::io(root, &error))?
        .join("tree");
    fresh_folder(&folder)?;
    let mut args: Vec<OsString> = ["ls-tree", "-r", "-z", "--name-only", "HEAD", "--"]
        .map(OsString::from)
        .into();
    args.push(opt_in_path().into_os_string());
    args.extend([Repo::GENERATIONS_DIR_REL, Repo::LEGACY_STORE_DIR_REL].map(OsString::from));
    let listed = git::checked(root, &args)?;
    for rel in git::nul_separated(&listed) {
        let object = format!("HEAD:{rel}");
        let text = git::checked(root, ["show", object.as_str()])?;
        let path = folder.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, &error))?;
        }
        fs::write(&path, text).map_err(|error| StoreError::io(&path, &error))?;
    }
    let tree = read_tree(&Repo {
        main_root: folder.clone(),
        class: Class::Legacy07,
    });
    remove_folder(&folder)?;
    let tree = tree?;
    if tree.generation.id != import {
        return Err(ImportError::Internal {
            detail: format!(
                "HEAD holds generation {}, not the unfinished import {import}",
                tree.generation.id
            ),
        });
    }
    Ok(tree)
}

/// Copies the repository's configuration and rule files into a dry run's
/// folder, so step 9 there skips what it skips in the repository.
fn seed(repository: &Repo, output: &Repo) -> Result<(), ImportError> {
    for (source, target) in [
        (repository.config(), output.config()),
        (repository.rules(), output.rules()),
    ] {
        match fs::read(&source) {
            Ok(bytes) => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, &error))?;
                }
                fs::write(&target, bytes).map_err(|error| StoreError::io(&target, &error))?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(StoreError::io(&source, &error).into()),
        }
    }
    Ok(())
}

/// The last release of the release record store, written by step 5 to
/// `.ea/local/release/<version>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LastRelease {
    /// The released version.
    version: String,
    /// The tag the release approved; `None` when the record names none.
    tag: Option<String>,
    /// The commit the release was cut from, a legacy commit id.
    sha: Option<String>,
}

/// The last row of the release record store whose status is `released`.
fn last_release(tree: &LegacyTree) -> Result<Option<LastRelease>, ImportError> {
    let Some(store) = &tree.releases.record else {
        return Ok(None);
    };
    let Some(row) = store
        .rows
        .iter()
        .rev()
        .find(|row| row.payload.status == "released")
    else {
        return Ok(None);
    };
    let record = &row.payload;
    // The version names a file, so it must be one plain name.
    let plain = !record.version.is_empty()
        && record.version != "."
        && record.version != ".."
        && record
            .version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if !plain {
        return Err(ConvertError::Unconvertible {
            subject: format!("release {}", record.key),
            reason: format!("version {:?} cannot name a file", record.version),
        }
        .into());
    }
    Ok(Some(LastRelease {
        version: record.version.clone(),
        tag: record
            .approved_inputs
            .as_ref()
            .and_then(|inputs| inputs.get("tag"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        sha: record.source_sha.clone(),
    }))
}

/// One import underway.
struct Import<'a> {
    host: &'a Host,
    mode: Mode,
    dry_run: bool,
    /// The last step this import's journal rows marked done when it
    /// started; `None` for a first run.
    resume_after: Option<Step>,
    /// The tree read: the repository's own, or the `--from` tree of a
    /// merge.
    tree: LegacyTree,
    source_root: PathBuf,
    source_label: SourceTree,
    /// The `--from` tree of a hand-over and its main checkout.
    hand_over: Option<(LegacyTree, PathBuf)>,
    repository: Repo,
    /// Where the steps write: the repository, the shadow build or the dry
    /// run's folder.
    output: Repo,
    /// The project code the log's records carry.
    project: ProjectCode,
    journal: Option<Journal>,
    receipts: ReceiptFile,
    receipt: Receipt,
    /// The conversion, built once by the first step that needs it.
    conversion: Option<Conversion>,
    actions: Vec<Action>,
}

impl Import<'_> {
    /// Runs every step after the last one this import's journal rows mark
    /// done.
    fn steps(&mut self) -> Result<(), ImportError> {
        let converts = self.mode == Mode::Convert;
        let writes_git = self.writes_repository();
        for step in Step::ALL {
            if self.resume_after.is_some_and(|done| step <= done) {
                continue;
            }
            let work: fn(&mut Self) -> Result<(), ImportError> = match step {
                // Checked before the generation id that keys the journal
                // was known, and again on every rerun.
                Step::Preconditions | Step::Detect | Step::Generation => |_| Ok(()),
                Step::State => Self::write_state,
                Step::Seals => Self::write_committed,
                Step::Release => Self::write_release,
                // A dry run lists the leases without settling them.
                Step::Leases if converts => Self::settle_leases,
                Step::Tidy if converts && writes_git => Self::tidy,
                Step::Remove if writes_git => Self::remove_legacy_paths,
                Step::Config => Self::write_config,
                Step::Blocks if converts && writes_git => Self::write_blocks,
                Step::Gate => Self::gate,
                // The renumbering of step 3b happens inside step 3's
                // conversion; the other steps have no part in this mode.
                Step::Collisions | Step::Leases | Step::Tidy | Step::Remove | Step::Blocks => {
                    continue;
                }
            };
            self.record(step, Status::Started)?;
            let before = if self.dry_run {
                Some(self.sizes()?)
            } else {
                None
            };
            if let Err(error) = work(self) {
                if let Some(journal) = &mut self.journal {
                    // Best effort: the step's own error is the one to report.
                    let _ = journal.record(step, Status::Failed);
                }
                return Err(error);
            }
            if let Some(before) = before {
                let after = self.sizes()?;
                self.plan(step, &before, &after);
            }
            if !self.dry_run {
                self.receipts.put(self.receipt.clone());
                self.receipts.write(&self.output)?;
            }
            self.record(step, Status::Done)?;
        }
        Ok(())
    }

    fn record(&mut self, step: Step, status: Status) -> Result<(), ImportError> {
        if let Some(journal) = &mut self.journal {
            journal.record(step, status)?;
        }
        Ok(())
    }

    /// Whether an earlier run of this import finished step 3, so its own
    /// records are already in the repository.
    fn resumed(&self) -> bool {
        self.resume_after.is_some_and(|done| done >= Step::State)
    }

    /// Whether the steps write the repository itself: neither a dry run
    /// nor a shadow import does, so neither runs a git-side step.
    fn writes_repository(&self) -> bool {
        !self.dry_run && self.mode != Mode::Shadow
    }

    fn convert(&self) -> Result<Conversion, ImportError> {
        let tiers: Tiers;
        let counterpart = match (&self.hand_over, self.mode) {
            (_, Mode::Merge) => {
                tiers = self.merge_tiers()?;
                Counterpart::Merge(&tiers)
            }
            (Some((from, _)), _) => Counterpart::HandOver(from),
            (None, _) => Counterpart::Alone,
        };
        Ok(prepare(&self.tree, counterpart)?)
    }

    /// The repository's state a merge meets. On a rerun the keys in both
    /// inputs are this import's own records: its first run wrote nothing
    /// until no key was in both. They are left out, so the rerun meets the
    /// state the first run met.
    fn merge_tiers(&self) -> Result<Tiers, ImportError> {
        let tiers = committed::read(&self.repository)?;
        if !self.resumed() {
            return Ok(tiers);
        }
        match prepare(&self.tree, Counterpart::Merge(&tiers)) {
            Err(ConvertError::KeyCollision { keys }) => Ok(without_keys(tiers, &keys)),
            Ok(_) | Err(_) => Ok(tiers),
        }
    }

    fn take_conversion(&mut self) -> Result<Conversion, ImportError> {
        match self.conversion.take() {
            Some(conversion) => Ok(conversion),
            None => self.convert(),
        }
    }

    /// Step 3: the sources and counts of the receipt, and the `state`
    /// stream.
    fn write_state(&mut self) -> Result<(), ImportError> {
        let conversion = self.take_conversion()?;
        let before = state_tally(&self.output)?;
        let log = Log::open(
            &self.output,
            self.project.clone(),
            self.host.writer.clone(),
            |_| {},
        )?;
        conversion.write_state(&self.output, log)?;
        let after = state_tally(&self.output)?;
        let mut sources = receipt::source_files(&self.tree, &self.source_root, self.source_label)?;
        if let Some((from, root)) = &self.hand_over {
            sources.extend(receipt::source_files(from, root, SourceTree::From)?);
        }
        let mut counts = receipt::counts(&self.tree, &conversion);
        for (collection, count) in &mut counts {
            if count.destination == Destination::State {
                let added = |tally: &BTreeMap<String, usize>| {
                    tally.get(collection.as_str()).copied().unwrap_or_default()
                };
                count.written = added(&after).saturating_sub(added(&before));
            }
        }
        self.receipt.sources = sources;
        self.receipt.counts = counts;
        self.receipt.aliases = conversion.aliases().len();
        self.conversion = Some(conversion);
        Ok(())
    }

    /// Step 4: the seals and the Decision rows.
    fn write_committed(&mut self) -> Result<(), ImportError> {
        let conversion = self.take_conversion()?;
        let before = committed::read(&self.output)?;
        if self.resumed() {
            self.fill_committed(&conversion, &before)?;
        } else {
            conversion.write_committed(&self.output)?;
        }
        let after = committed::read(&self.output)?;
        for (collection, written) in [
            ("milestone", after.seals.len() - before.seals.len()),
            ("decision", after.decisions.len() - before.decisions.len()),
        ] {
            if let Some(count) = self.receipt.counts.get_mut(collection) {
                count.written = written;
            }
        }
        self.conversion = Some(conversion);
        Ok(())
    }

    /// Step 4 of a rerun: writes only the seals and Decision rows an
    /// earlier run of this import left unwritten, by key. A seal is never
    /// rewritten, so the conversion is written aside in the import folder,
    /// read back and compared.
    fn fill_committed(&self, conversion: &Conversion, before: &Tiers) -> Result<(), ImportError> {
        let folder = self
            .output
            .runtime(RuntimeKind::Import)
            .map_err(|error| StoreError::io(&self.output.main_root, &error))?
            .join("committed");
        fresh_folder(&folder)?;
        let aside = Repo {
            main_root: folder,
            class: Class::Managed,
        };
        conversion.write_committed(&aside)?;
        let built = committed::read(&aside)?;
        remove_folder(&aside.main_root)?;
        let writer = CommittedWriter::import();
        for seal in &built.seals {
            if before
                .seals
                .iter()
                .all(|kept| kept.milestone != seal.milestone)
            {
                committed::write_seal(&self.output, seal, &writer)?;
            }
        }
        let rows: Vec<_> = built
            .decisions
            .into_iter()
            .filter(|row| before.decisions.iter().all(|kept| kept.key != row.key))
            .collect();
        committed::append_decisions(&self.output, &rows, &writer)?;
        Ok(())
    }

    /// Step 5: the last release, unless its file exists.
    fn write_release(&mut self) -> Result<(), ImportError> {
        let Some(release) = last_release(&self.tree)? else {
            return Ok(());
        };
        let rel = native(Repo::LOCAL_RELEASE_DIR_REL).join(format!("{}.json", release.version));
        if self.output.main_root.join(&rel).exists() {
            return Ok(());
        }
        // Serializing three strings cannot fail.
        let mut bytes = serde_json::to_vec_pretty(&release).unwrap_or_default();
        bytes.push(b'\n');
        committed::write_file(&self.output, &rel, &bytes, None)?;
        Ok(())
    }

    /// Step 6: each lease worktree of the repository is removed with its
    /// branch, or moved under `.ea/worktrees/` when quarantined; a dry run
    /// lists each one instead, with its branch and uncommitted entries.
    fn settle_leases(&mut self) -> Result<(), ImportError> {
        let root = self.repository.main_root.clone();
        for lease in worktrees::leases(&root)? {
            if self.dry_run {
                self.actions.push(lease_action(&root, &lease));
            } else {
                worktrees::settle(&self.repository, &lease)?;
            }
        }
        Ok(())
    }

    /// Step 7: every untracked file under `.ea/` that is no path of the
    /// managed layout moves to `archive/<date>-v07-layout/`, with one
    /// `MANIFEST.tsv` line `from<TAB>to<TAB>bytes`. `.ea/config.yaml`
    /// stays for step 9, and `.ea/local/` and `.ea/worktrees/` are not
    /// looked into. Folders the moves empty are removed, so no 0.7 folder
    /// keeps the tree a 0.7 tree once step 8 removed the tracked files.
    fn tidy(&mut self) -> Result<(), ImportError> {
        let root = self.repository.main_root.clone();
        let exclude_local = format!(":(exclude){}", bare(Repo::LOCAL_DIR_REL));
        let exclude_worktrees = format!(":(exclude){}", bare(Repo::WORKTREES_DIR_REL));
        let listed = git::checked(
            &root,
            [
                "ls-files",
                "--others",
                "-z",
                "--",
                bare(Repo::EA_DIR_REL),
                exclude_local.as_str(),
                exclude_worktrees.as_str(),
            ],
        )?;
        let moved: Vec<PathBuf> = git::nul_separated(&listed)
            .map(PathBuf::from)
            .filter(|rel| classify(rel) == PathClass::Unknown && !is_legacy_config(rel))
            .collect();
        if moved.is_empty() {
            return Ok(());
        }
        let at = now()?;
        let date = at.as_str().get(..DATE_LEN).unwrap_or_default();
        let archive = self
            .repository
            .local(LocalKind::Archive)
            .map_err(|error| StoreError::io(&root, &error))?
            .join(format!("{date}-v07-layout"));
        let ea = root.join(native(Repo::EA_DIR_REL));
        let mut manifest = String::new();
        for rel in moved {
            let from = root.join(&rel);
            let to = archive.join(rel.strip_prefix(bare(Repo::EA_DIR_REL)).unwrap_or(&rel));
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, &error))?;
            }
            let bytes = fs::metadata(&from)
                .map_err(|error| StoreError::io(&from, &error))?
                .len();
            fs::rename(&from, &to).map_err(|error| StoreError::io(&from, &error))?;
            remove_empty_folders(&ea, from.parent());
            let to_rel = to.strip_prefix(&root).unwrap_or(&to);
            manifest.push_str(&format!("{}\t{}\t{bytes}\n", slash(&rel), slash(to_rel)));
        }
        let path = archive.join("MANIFEST.tsv");
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(manifest.as_bytes()))
            .map_err(|error| StoreError::io(&path, &error))?;
        Ok(())
    }

    /// Step 8: removes the committed 0.7 paths from the index and the
    /// working tree: both markers, the generations, the release stores,
    /// the artifacts, the bench thresholds, the triage file and a tracked
    /// `state.json`. git refuses a file with changes, which step 0 rules
    /// out.
    fn remove_legacy_paths(&mut self) -> Result<(), ImportError> {
        let mut args: Vec<OsString> = ["rm", "-r", "-q", "--ignore-unmatch", "--"]
            .map(OsString::from)
            .into();
        args.push(opt_in_path().into_os_string());
        args.extend(Repo::LEGACY_REMOVED_PATHSPECS.map(OsString::from));
        git::checked(&self.repository.main_root, &args)?;
        Ok(())
    }

    /// Step 9: the configuration and rule files of the tree read; a
    /// converting import then removes `.ea/config.yaml` from the index.
    ///
    /// A merge keeps the repository's `.ea/config.toml` byte for byte and
    /// its rule source: the 0.7 file is converted in memory and each leaf
    /// that differs from the kept file goes to `config-report.json`.
    fn write_config(&mut self) -> Result<(), ImportError> {
        if self.mode == Mode::Merge {
            merge_config(&self.source_root, &self.output, &self.tree.project)?;
            return Ok(());
        }
        let no_user_file = self
            .output
            .main_root
            .join(Journal::relative_path())
            .with_file_name(NO_USER_FILE);
        import_config(&ConfigImport {
            source: &self.source_root,
            output: &self.output,
            user_source: &no_user_file,
            user_output: &no_user_file,
            project: &self.tree.project,
            writer: &CommittedWriter::import(),
        })?;
        if self.writes_repository() {
            git::checked(
                &self.repository.main_root,
                [
                    "rm",
                    "-q",
                    "--ignore-unmatch",
                    "--",
                    Repo::LEGACY_CONFIG_REL,
                ],
            )?;
        }
        Ok(())
    }

    /// Step 10: the managed blocks of `.gitignore` and `.gitattributes`,
    /// each replacing the block between its markers or appended when the
    /// file holds none; the lines outside the markers stay.
    fn write_blocks(&mut self) -> Result<(), ImportError> {
        for (name, block) in [
            (".gitignore", GITIGNORE_BLOCK),
            (".gitattributes", GITATTRIBUTES_BLOCK),
        ] {
            let path = self.repository.main_root.join(name);
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
                Err(error) => return Err(StoreError::io(&path, &error).into()),
            };
            let updated = with_block(&text, block);
            if updated != text {
                fs::write(&path, updated).map_err(|error| StoreError::io(&path, &error))?;
            }
        }
        Ok(())
    }

    /// Step 11: the leak gate over the committed files the import leaves,
    /// and their size; then, when the import writes the repository, the
    /// staging.
    fn gate(&mut self) -> Result<(), ImportError> {
        self.leak_gate()?;
        if self.writes_repository() {
            self.stage()?;
        }
        Ok(())
    }

    /// Stages `.ea`, `.gitignore` and `.gitattributes` and writes each
    /// staged path with the sha256 of its bytes to the receipt's
    /// `staged[]`. Nothing is committed.
    fn stage(&mut self) -> Result<(), ImportError> {
        let root = self.repository.main_root.clone();
        let paths: Vec<&str> = [bare(Repo::EA_DIR_REL), ".gitignore", ".gitattributes"]
            .into_iter()
            .filter(|path| root.join(path).exists())
            .collect();
        let mut add = vec!["add", "-A", "--"];
        add.extend(&paths);
        git::checked(&root, &add)?;
        let mut diff = vec![
            "diff",
            "--cached",
            "--name-status",
            "--no-renames",
            "-z",
            "--",
        ];
        diff.extend(&paths);
        let listed = git::checked(&root, &diff)?;
        let fields: Vec<&str> = git::nul_separated(&listed).collect();
        let (pairs, _) = fields.as_chunks::<2>();
        let mut staged = Vec::new();
        for [status, path] in pairs {
            let sha256 = if *status == "D" {
                None
            } else {
                let file = root.join(path);
                let bytes = fs::read(&file).map_err(|error| StoreError::io(&file, &error))?;
                Some(sha256_hex(&bytes))
            };
            staged.push(Staged {
                path: (*path).to_owned(),
                sha256,
            });
        }
        self.receipt.staged = staged;
        Ok(())
    }

    /// The leak gate over the committed files the import leaves, and their
    /// size.
    fn leak_gate(&mut self) -> Result<(), ImportError> {
        let mut files = vec![self.output.config(), self.output.rules()];
        let state = self.output.main_root.join(Repo::SEAL_DIR_REL);
        files.extend(files_under(&state)?);
        let mut bytes = 0;
        let mut findings = Vec::new();
        for path in files {
            let content = match fs::read(&path) {
                Ok(content) => content,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(StoreError::io(&path, &error).into()),
            };
            bytes += content.len() as u64;
            let rel = path.strip_prefix(&self.output.main_root).unwrap_or(&path);
            for (index, line) in String::from_utf8_lossy(&content).lines().enumerate() {
                if scrub_text(line) != line {
                    findings.push(format!("{}:{}", slash(rel), index + 1));
                }
            }
        }
        if !findings.is_empty() {
            return Err(ImportError::Leak { findings });
        }
        self.receipt.committed_bytes = bytes;
        self.receipt.at = Some(now()?);
        Ok(())
    }

    /// The size of every file under the output's `.ea/`, by its path
    /// relative to the output, the writer lock excepted.
    fn sizes(&self) -> Result<BTreeMap<PathBuf, u64>, ImportError> {
        let lock = self
            .output
            .runtime_file(RuntimeFile::WriterLock)
            .map_err(|error| StoreError::io(&self.output.main_root, &error))?;
        let mut sizes = BTreeMap::new();
        for path in files_under(&self.output.main_root.join(native(Repo::EA_DIR_REL)))? {
            if path == lock {
                continue;
            }
            let length = fs::metadata(&path)
                .map_err(|error| StoreError::io(&path, &error))?
                .len();
            let rel = path
                .strip_prefix(&self.output.main_root)
                .unwrap_or(&path)
                .to_path_buf();
            sizes.insert(rel, length);
        }
        Ok(sizes)
    }

    /// Adds one action per file `step` wrote or grew.
    fn plan(
        &mut self,
        step: Step,
        before: &BTreeMap<PathBuf, u64>,
        after: &BTreeMap<PathBuf, u64>,
    ) {
        for (rel, &length) in after {
            let (action, bytes) = match before.get(rel) {
                None => (ActionKind::Write, length),
                Some(&old) if length > old => (ActionKind::Append, length - old),
                Some(_) => continue,
            };
            self.actions.push(Action {
                step,
                action,
                from: self.read_by(step, rel),
                to: slash(rel),
                bytes,
                lease: None,
            });
        }
    }

    /// What `step` reads to write `to`.
    fn read_by(&self, step: Step, to: &Path) -> String {
        match step {
            Step::Release => format!("{}release_record.jsonl", Repo::LEGACY_STORE_DIR_REL),
            Step::Config if to.file_name().is_some_and(|name| name == "rules.yaml") => {
                Repo::RULES_REL.to_owned()
            }
            Step::Config => Repo::LEGACY_CONFIG_REL.to_owned(),
            Step::Preconditions
            | Step::Detect
            | Step::Generation
            | Step::State
            | Step::Collisions
            | Step::Seals
            | Step::Leases
            | Step::Tidy
            | Step::Remove
            | Step::Blocks
            | Step::Gate => format!("{}/", slash(&self.tree.generation.dir)),
        }
    }
}

/// The dry run's row for one lease worktree of the repository at `root`.
fn lease_action(root: &Path, lease: &Lease) -> Action {
    let (action, to) = if lease.missing {
        (ActionKind::Prune, String::new())
    } else if lease.quarantined() {
        (
            ActionKind::Move,
            slash(&native(Repo::WORKTREES_DIR_REL).join(&lease.name)),
        )
    } else {
        (ActionKind::Remove, String::new())
    };
    Action {
        step: Step::Leases,
        action,
        from: slash(lease.path.strip_prefix(root).unwrap_or(&lease.path)),
        to,
        bytes: 0,
        lease: Some(LeaseFacts {
            branch: lease.branch.clone(),
            uncommitted: lease.uncommitted,
        }),
    }
}

/// Whether `rel` is the 0.7 configuration file, which step 9 reads and
/// then removes.
fn is_legacy_config(rel: &Path) -> bool {
    rel == Path::new(Repo::LEGACY_CONFIG_REL)
}

/// Removes `dir` and each parent below `stop` while it is empty.
fn remove_empty_folders(stop: &Path, mut dir: Option<&Path>) {
    while let Some(folder) = dir {
        // A folder that still holds an entry refuses, which ends the walk.
        if folder == stop || fs::remove_dir(folder).is_err() {
            return;
        }
        dir = folder.parent();
    }
}

/// Returns `text` with `block` in place of the lines from its first line
/// to its last, or appended on a line of its own when `text` holds no such
/// pair of marker lines.
fn with_block(text: &str, block: &str) -> String {
    let marker = |line: &str| line.trim_end_matches(['\r', '\n']).to_owned();
    let begin = block.lines().next().unwrap_or_default();
    let end = block.lines().last().unwrap_or_default();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let start = lines.iter().position(|line| marker(line) == begin);
    let stop = start.and_then(|start| {
        lines[start..]
            .iter()
            .position(|line| marker(line) == end)
            .map(|offset| start + offset)
    });
    if let (Some(start), Some(stop)) = (start, stop) {
        return [
            lines[..start].concat(),
            block.to_owned(),
            lines[stop + 1..].concat(),
        ]
        .concat();
    }
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(block);
    out
}

/// `tiers` without the seals, Decision rows and `state` records an
/// earlier run of a merge wrote: those under one of `keys`, the keys in
/// both inputs, and those under a key that run moved.
///
/// Step 3 appends the moves first and the entities right after them, so
/// that run's moves are the alias records just before its first record
/// under one of `keys`.
fn without_keys(tiers: Tiers, keys: &[Collision]) -> Tiers {
    let mut own: BTreeSet<&str> = keys
        .iter()
        .map(|collision| collision.key.as_str())
        .collect();
    let first = tiers
        .state
        .iter()
        .position(|record| record_key(record).is_some_and(|key| own.contains(key)));
    if let Some(first) = first {
        for record in tiers.state[..first].iter().rev() {
            let Payload::Inline(Body::ImportAlias(alias)) = &record.payload else {
                break;
            };
            own.insert(alias.new_key.as_str());
        }
    }
    let own: BTreeSet<String> = own.into_iter().map(str::to_owned).collect();
    let names_own = |record: &Record| record_key(record).is_some_and(|key| own.contains(key));
    Tiers {
        seals: tiers
            .seals
            .into_iter()
            .filter(|seal| !own.contains(seal.milestone.as_str()))
            .collect(),
        decisions: tiers
            .decisions
            .into_iter()
            .filter(|row| !own.contains(row.key.as_str()))
            .collect(),
        state: tiers
            .state
            .into_iter()
            .filter(|record| !names_own(record))
            .collect(),
    }
}

/// The key a `state` record is filed under: an entity's, a legacy
/// Decision's or the new key of a move; `None` for any other record.
fn record_key(record: &Record) -> Option<&str> {
    match &record.payload {
        Payload::Inline(Body::LegacyEntity(entity)) => Some(&entity.key),
        Payload::Inline(Body::LegacyDecision(decision)) => Some(&decision.key),
        Payload::Inline(Body::ImportAlias(alias)) => Some(&alias.new_key),
        Payload::Inline(_) | Payload::Blob { .. } => None,
    }
}

/// The `state` records of `repo` per legacy collection: `legacy.entity`
/// records by the collection they name, and `memory.note` records as
/// `memory`. A body held in a blob is read from it for its collection.
fn state_tally(repo: &Repo) -> Result<BTreeMap<String, usize>, ImportError> {
    let blobs = repo
        .runtime(RuntimeKind::Blobs)
        .map_err(|error| StoreError::io(&repo.main_root, &error))?;
    let mut tally = BTreeMap::new();
    for record in committed::read(repo)?.state {
        let collection = match record.payload {
            Payload::Inline(Body::LegacyEntity(entity)) => entity.collection,
            Payload::Inline(Body::MemoryNote(_)) => "memory".to_owned(),
            Payload::Blob {
                kind: Kind::LegacyEntity,
                blob,
            } => {
                let digest = blob.blob.as_str();
                let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
                let path = blobs.join(&hex[..2]).join(hex);
                let bytes = fs::read(&path).map_err(|error| StoreError::io(&path, &error))?;
                serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|body| body.get("collection")?.as_str().map(str::to_owned))
                    .unwrap_or_default()
            }
            Payload::Blob {
                kind: Kind::MemoryNote,
                ..
            } => "memory".to_owned(),
            Payload::Inline(_) | Payload::Blob { .. } => continue,
        };
        *tally.entry(collection).or_insert(0) += 1;
    }
    Ok(tally)
}

/// Every file under `dir`, recursively, in path order; an absent folder
/// has none.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>, ImportError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(StoreError::io(dir, &error).into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| StoreError::io(dir, &error))?;
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|error| StoreError::io(&path, &error))?
            .is_dir()
        {
            files.extend(files_under(&path)?);
        } else {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::older_than_bridge;

    #[test]
    fn import_preconditions_take_only_07_plugins_below_074_as_old() {
        for old in ["0.7.3", "0.7.0", "0.7.4rc1", "0.7.4.dev1", "0.6.9", "0.2.0"] {
            assert!(older_than_bridge(old), "{old}");
        }
        for current in [
            "0.7.4",
            "0.7.4.post1",
            "0.7.5",
            "0.8.0",
            "1.0.0",
            "0.1.0",
            "0.1.0-dev.3",
            "latest",
            "",
            "0.7",
            "x.7.3",
        ] {
            assert!(!older_than_bridge(current), "{current}");
        }
    }
}
