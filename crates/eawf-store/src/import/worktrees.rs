//! The lease worktrees of a 0.7 tree: each one under the 0.7.4 workspace
//! folder is removed with its branch when it holds nothing, and moved under
//! `.ea/worktrees/` with its branch and its uncommitted work otherwise.
//! Nothing here passes `--force`, so git itself refuses to drop work.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_layout::Repo;

use super::git;
use super::legacy::opt_in_path;
use super::native;
use super::run::ImportError;
use crate::error::StoreError;

/// The prefix of a branch in `git worktree list --porcelain`.
const HEADS: &str = "refs/heads/";

/// One lease worktree, as the import found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    /// Its folder, as git lists it.
    pub(crate) path: PathBuf,
    /// Its folder's name, which names its place under `.ea/worktrees/`.
    pub(crate) name: String,
    /// The branch checked out in it; `None` on a detached head.
    pub(crate) branch: Option<String>,
    /// Its staged, unstaged and untracked entries.
    pub(crate) uncommitted: usize,
    /// Whether every commit of its branch has a patch-equivalent commit on
    /// the main checkout's branch; never on a detached head, whose own
    /// commits cannot be told apart.
    pub(crate) landed: bool,
    /// Whether git lists it as prunable: its folder is gone, so nothing in
    /// it can be read, moved or removed.
    pub(crate) missing: bool,
}

impl Lease {
    /// Whether the lease holds anything the integration branch lacks; such
    /// a lease is moved, never removed.
    pub(crate) const fn quarantined(&self) -> bool {
        self.uncommitted > 0 || !self.landed
    }
}

/// Lists the lease worktrees of the repository at `main_root`, in the
/// order git lists them.
///
/// The main checkout's branch is the integration branch, as 0.7.4 judges
/// it: its Milestone branch is checked out there while a Milestone runs.
///
/// # Errors
///
/// [`ImportError::Internal`] when a git call fails.
pub(crate) fn leases(main_root: &Path) -> Result<Vec<Lease>, ImportError> {
    let folder = workspaces(main_root);
    let listed = git::checked(main_root, ["worktree", "list", "--porcelain", "-z"])?;
    let mut leases = Vec::new();
    for Listed {
        path,
        branch,
        prunable,
    } in worktrees(&listed)
    {
        if !path.starts_with(&folder) {
            continue;
        }
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if prunable {
            leases.push(Lease {
                path,
                name,
                branch,
                uncommitted: 0,
                landed: false,
                missing: true,
            });
            continue;
        }
        let status = git::checked(
            &path,
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ],
        )?;
        let uncommitted = git::nul_separated(&status).count();
        let landed = match &branch {
            Some(branch) => {
                let head = format!("{HEADS}{branch}");
                let cherry = git::checked(main_root, ["cherry", "HEAD", head.as_str()])?;
                cherry.lines().all(|line| !line.starts_with('+'))
            }
            None => false,
        };
        leases.push(Lease {
            path,
            name,
            branch,
            uncommitted,
            landed,
            missing: false,
        });
    }
    Ok(leases)
}

/// Settles one lease of `repo`: a missing one's record is dropped with a
/// plain `git worktree prune`, keeping its branch; a quarantined one is
/// moved to `.ea/worktrees/<name>` keeping its branch and every
/// uncommitted file; any other is removed, then its branch is deleted
/// with `git branch -d`.
///
/// `git worktree prune` drops the record of every worktree whose folder
/// is gone, as git has no prune of one entry; each such record names
/// nothing left on disk.
///
/// `git branch -d` refuses a branch whose commits reached the integration
/// branch by cherry-pick only, as they are not its ancestors; that branch
/// stays, holding nothing the integration branch lacks.
///
/// # Errors
///
/// [`ImportError::Internal`] when git refuses the move or the removal, and
/// [`ImportError::Store`] when `.ea/worktrees/` cannot be created.
pub(crate) fn settle(repo: &Repo, lease: &Lease) -> Result<(), ImportError> {
    let root = repo.main_root.as_path();
    if lease.missing {
        git::checked(root, ["worktree", "prune"])?;
        return Ok(());
    }
    if lease.quarantined() {
        let target = repo.worktree(&lease.name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, &error))?;
        }
        git::checked(
            root,
            [
                OsStr::new("worktree"),
                OsStr::new("move"),
                lease.path.as_os_str(),
                target.as_os_str(),
            ],
        )?;
        return Ok(());
    }
    git::checked(
        root,
        [
            OsStr::new("worktree"),
            OsStr::new("remove"),
            lease.path.as_os_str(),
        ],
    )?;
    if let Some(branch) = &lease.branch {
        git::run(root, ["branch", "-d", branch.as_str()])?;
    }
    Ok(())
}

/// The folder 0.7.4 makes lease worktrees in: `workspaces/` in the local
/// folder of the tier its opt-in declaration names, which is that file's
/// name up to its first `-`.
fn workspaces(main_root: &Path) -> PathBuf {
    let declaration = opt_in_path();
    let name = declaration
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let tier = name.split('-').next().unwrap_or_default();
    main_root
        .join(native(Repo::LOCAL_DIR_REL))
        .join(tier)
        .join("workspaces")
}

/// One worktree of `git worktree list --porcelain -z`.
struct Listed {
    path: PathBuf,
    /// The branch checked out in it; `None` on a detached head.
    branch: Option<String>,
    /// Whether git marks it prunable: its folder is gone.
    prunable: bool,
}

/// Each worktree in the output of `git worktree list --porcelain -z`: one
/// NUL-ended attribute per field, an empty field after each worktree.
fn worktrees(listed: &str) -> Vec<Listed> {
    let mut found = Vec::new();
    let mut current: Option<Listed> = None;
    for field in listed.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            found.extend(current.take());
            current = Some(Listed {
                path: PathBuf::from(path),
                branch: None,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(branch) = field.strip_prefix("branch ") {
                entry.branch = Some(branch.strip_prefix(HEADS).unwrap_or(branch).to_owned());
            } else if field == "prunable" || field.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    found.extend(current);
    found
}
