//! Staging and committing named paths, leaving every other change in the
//! index and the working tree as it was.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::run::{self, GitError};

/// Stages `paths`, relative to the worktree `root`, leaving every other
/// change as it was.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when `git add` fails, as for a path that does not
/// exist.
pub fn stage_paths(root: &Path, paths: &[PathBuf]) -> Result<(), GitError> {
    let mut add: Vec<&OsStr> = vec!["add".as_ref(), "--".as_ref()];
    add.extend(paths.iter().map(|path| path.as_os_str()));
    run::checked(root, &add).map(drop)
}

/// Stages `paths` and records them, and only them, in one commit on the
/// current branch; in a repository with no commit yet it is the root
/// commit. Other staged or unstaged changes stay where they were.
///
/// `root` is the worktree to commit in; `paths` are relative to it and
/// must exist; `message` is the whole commit message. Hooks run, as for
/// any commit, and nothing is pushed.
///
/// Returns the full hash of the new commit.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when `git add`, `git commit` or the read of the
/// new hash fails, as a refusing hook or a missing identity makes it.
pub fn commit_paths(root: &Path, paths: &[PathBuf], message: &str) -> Result<String, GitError> {
    stage_paths(root, paths)?;
    let mut commit: Vec<&OsStr> = vec![
        "commit".as_ref(),
        "--quiet".as_ref(),
        "--message".as_ref(),
        message.as_ref(),
        "--only".as_ref(),
        "--".as_ref(),
    ];
    commit.extend(paths.iter().map(|path| path.as_os_str()));
    run::checked(root, &commit)?;
    let head = run::checked(root, &["rev-parse", "--verify", "HEAD"])?;
    Ok(head.trim().to_owned())
}
