//! Where a directory sits in git: its common and own git directories, and
//! the branch the remote names as its default.

use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};

use crate::run::{self, GitError};

/// The exit status `git` gives when the directory is in no repository.
const NOT_A_REPOSITORY: i32 = 128;

/// The remote-tracking ref whose target names the remote's default branch.
const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";

/// The git directories of the repository a directory lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// Whether the repository is bare.
    pub bare: bool,
    /// The common git directory, shared by every worktree; absolute.
    pub common_dir: PathBuf,
    /// The git directory of the worktree the directory lies in; absolute.
    pub git_dir: PathBuf,
}

impl Location {
    /// Whether the directory lies in a linked worktree, whose own git
    /// directory sits under the common one.
    #[must_use]
    pub fn linked(&self) -> bool {
        self.common_dir != self.git_dir
    }
}

/// Locates the repository `dir` lies in with one `git rev-parse`.
///
/// Returns `None` when `dir` lies in no repository.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it fails other than by finding no repository
/// or prints other than its three lines.
pub fn locate(dir: &Path) -> Result<Option<Location>, GitError> {
    let args = [
        "rev-parse",
        "--is-bare-repository",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let output = run::output(dir, args)?;
    if output.status == Some(NOT_A_REPOSITORY) {
        return Ok(None);
    }
    let lines: Vec<&str> = output.stdout.lines().collect();
    match (output.status, lines.as_slice()) {
        (Some(0), [bare, common_dir, git_dir]) => Ok(Some(Location {
            bare: *bare == "true",
            common_dir: native_path(common_dir),
            git_dir: native_path(git_dir),
        })),
        _ => Err(run::failed(&args, &output)),
    }
}

/// Returns the branch `origin/HEAD` points at, such as `dev`, or `None`
/// when the repository has no such ref, as a repository without a remote
/// or one cloned without its default branch has none.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started.
pub fn origin_default_branch(dir: &Path) -> Result<Option<String>, GitError> {
    let output = run::output(dir, ["symbolic-ref", "--quiet", "--short", ORIGIN_HEAD])?;
    if output.status != Some(0) {
        return Ok(None);
    }
    Ok(output
        .stdout
        .trim()
        .strip_prefix("origin/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned))
}

/// Rebuilds a path git printed with the platform separator: Git for
/// Windows prints `C:/repo`.
fn native_path(text: &str) -> PathBuf {
    PathBuf::from(text.replace('/', MAIN_SEPARATOR_STR))
}
