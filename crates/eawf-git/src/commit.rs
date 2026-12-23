//! Staging and committing named paths, leaving every other change in the
//! index and the working tree as it was.
//!
//! The commit of a worker Run's reported paths is made with plumbing
//! (`write-tree`, `commit-tree`, `update-ref`), so it runs no git hook in
//! the caller's process: the hooks run in a jail before it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use eawf_model::keys::{BatchKey, TaskKey};
use eawf_model::rows::RepoPath;

use crate::run::{self, GitError};

/// The Batch and Task a worker Run's commit is made for, written as its
/// only trailers.
#[derive(Debug, Clone, Copy)]
pub struct Trailers<'a> {
    /// The Batch, written `Batch: <key>`.
    pub batch: &'a BatchKey,
    /// The Task, written `Task: <key>`.
    pub task: &'a TaskKey,
}

/// A commit made with [`commit_index`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The full hash of the commit.
    pub sha: String,
    /// The full hash of its tree.
    pub tree: String,
}

/// Makes the index of the worktree `root` hold its HEAD with exactly
/// `paths` staged as the working tree has them, a deleted path as a
/// removal. Each path is taken literally, never as a pattern, and every
/// other change, staged or not, is left unstaged in the working tree.
///
/// Returns whether the index now differs from HEAD.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when the reset or `git add` fails, as for a path
/// that neither exists nor is tracked, or one the ignore rules cover.
pub fn stage_exactly(root: &Path, paths: &[RepoPath]) -> Result<bool, GitError> {
    run::checked(root, &["reset", "--quiet"])?;
    let mut add: Vec<&str> = vec!["--literal-pathspecs", "add", "--"];
    add.extend(paths.iter().map(RepoPath::as_str));
    run::checked(root, &add)?;
    let args = ["diff", "--cached", "--quiet"];
    let diff = run::output(root, args)?;
    match diff.status {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        Some(_) | None => Err(run::failed(&args, &diff)),
    }
}

/// Returns the absolute folder of the object store the worktree `root`
/// writes to, shared by every worktree of its repository.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when `root` is not in a git repository.
pub fn object_dir(root: &Path) -> Result<PathBuf, GitError> {
    let path = run::checked(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

/// Commits the index of the worktree `root` on its HEAD and moves the
/// checked-out branch to the commit, only if HEAD did not move meanwhile.
/// No git hook runs. The message is `message`, then one paragraph holding
/// exactly the `Batch:` and `Task:` trailers of `trailers`. The author
/// and committer are the repository's configured identity.
///
/// Returns the commit and its tree.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when a step fails: HEAD names no commit, the
/// identity is missing, or HEAD moved after it was read.
pub fn commit_index(
    root: &Path,
    message: &str,
    trailers: Trailers<'_>,
) -> Result<Committed, GitError> {
    let tree = run::checked(root, &["write-tree"])?.trim().to_owned();
    let head = run::checked(root, &["rev-parse", "--verify", "HEAD^{commit}"])?
        .trim()
        .to_owned();
    let trailers = format!("Batch: {}\nTask: {}", trailers.batch, trailers.task);
    let sha = run::checked(
        root,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            message,
            "-m",
            &trailers,
        ],
    )?
    .trim()
    .to_owned();
    run::checked(root, &["update-ref", "HEAD", &sha, &head])?;
    Ok(Committed { sha, tree })
}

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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use eawf_model::rows::RepoPath;

    use super::{Trailers, commit_index, object_dir, stage_exactly};
    use crate::GitError;

    type TestResult = Result<(), Box<dyn Error>>;

    fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!("git {} failed", args.join(" ")).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// A repository with the tracked files `kept` and `gone`.
    fn repository() -> Result<(tempfile::TempDir, std::path::PathBuf), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let dir = fs::canonicalize(root.path())?.join("main");
        fs::create_dir_all(&dir)?;
        git(&dir, &["init", "--quiet", "--initial-branch=main"])?;
        git(&dir, &["config", "user.name", "eawf fixture"])?;
        git(&dir, &["config", "user.email", ""])?;
        fs::write(dir.join("kept"), "one\n")?;
        fs::write(dir.join("gone"), "one\n")?;
        git(&dir, &["add", "kept", "gone"])?;
        git(&dir, &["commit", "--quiet", "-m", "one"])?;
        Ok((root, dir))
    }

    fn paths(names: &[&str]) -> Result<Vec<RepoPath>, Box<dyn Error>> {
        Ok(names
            .iter()
            .map(|name| RepoPath::try_from((*name).to_owned()))
            .collect::<Result<_, _>>()?)
    }

    #[test]
    fn stage_exactly_stages_the_listed_paths_literally_and_unstages_the_rest() -> TestResult {
        let (_root, dir) = repository()?;
        fs::write(dir.join("[ab]"), "listed\n")?;
        fs::write(dir.join("a"), "a pattern match\n")?;
        fs::write(dir.join("kept"), "two\n")?;
        git(&dir, &["add", "kept"])?;
        fs::remove_file(dir.join("gone"))?;

        assert!(stage_exactly(&dir, &paths(&["[ab]", "gone"])?)?);

        let status = git(&dir, &["status", "--porcelain=v1", "--untracked-files=all"])?;
        let mut lines: Vec<&str> = status.lines().collect();
        lines.sort_unstable();
        assert_eq!(lines, [" M kept", "?? a", "A  [ab]", "D  gone"], "{status}");
        Ok(())
    }

    #[test]
    fn stage_exactly_reports_no_change_for_no_paths_and_for_an_unchanged_path() -> TestResult {
        let (_root, dir) = repository()?;
        fs::write(dir.join("kept"), "two\n")?;
        git(&dir, &["add", "kept"])?;

        assert!(!stage_exactly(&dir, &[])?);
        assert!(!stage_exactly(&dir, &paths(&["gone"])?)?);
        assert_eq!(git(&dir, &["diff", "--cached", "--name-only"])?, "");
        Ok(())
    }

    #[test]
    fn stage_exactly_refuses_a_path_that_neither_exists_nor_is_tracked() -> TestResult {
        let (_root, dir) = repository()?;
        let refused = stage_exactly(&dir, &paths(&["absent"])?);
        assert!(
            matches!(refused, Err(GitError::Failed { .. })),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn commit_index_commits_the_index_with_exactly_one_batch_and_one_task_trailer() -> TestResult {
        let (_root, dir) = repository()?;
        let base = git(&dir, &["rev-parse", "HEAD"])?;
        fs::write(dir.join("new"), "new\n")?;
        fs::write(dir.join("kept"), "two\n")?;
        assert!(stage_exactly(&dir, &paths(&["new"])?)?);
        let (batch, task) = ("BAT-0001".parse()?, "ABC-0001".parse()?);

        let committed = commit_index(
            &dir,
            "feat: add new\n\nTask: ABC-0009 in the body is no trailer.",
            Trailers {
                batch: &batch,
                task: &task,
            },
        )?;

        assert_eq!(git(&dir, &["rev-parse", "HEAD"])?.trim(), committed.sha);
        assert_eq!(git(&dir, &["rev-parse", "HEAD^"])?, base);
        assert_eq!(
            git(&dir, &["rev-parse", "HEAD^{tree}"])?.trim(),
            committed.tree
        );
        assert_eq!(
            git(&dir, &["log", "-1", "--format=%(trailers:only,unfold)"])?,
            "Batch: BAT-0001\nTask: ABC-0001\n\n"
        );
        assert_eq!(
            git(&dir, &["show", "--name-only", "--format=", "HEAD"])?,
            "new\n"
        );
        assert_eq!(git(&dir, &["status", "--porcelain=v1"])?, " M kept\n");
        Ok(())
    }

    #[test]
    fn commit_index_and_object_dir_refuse_a_folder_outside_any_repository() -> TestResult {
        let root = tempfile::tempdir()?;
        let (batch, task) = ("BAT-0001".parse()?, "ABC-0001".parse()?);
        let trailers = Trailers {
            batch: &batch,
            task: &task,
        };
        let refused = commit_index(root.path(), "feat: none", trailers);
        assert!(
            matches!(refused, Err(GitError::Failed { .. })),
            "{refused:?}"
        );
        let refused = object_dir(root.path());
        assert!(
            matches!(refused, Err(GitError::Failed { .. })),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn object_dir_names_the_shared_store_from_a_linked_worktree() -> TestResult {
        let (_root, dir) = repository()?;
        let tree = dir.join("trees").join("one");
        let tree_arg = tree.to_string_lossy().into_owned();
        git(
            &dir,
            &["worktree", "add", "--quiet", "-b", "one", &tree_arg],
        )?;
        assert_eq!(
            fs::canonicalize(object_dir(&tree)?)?,
            fs::canonicalize(dir.join(".git").join("objects"))?
        );
        Ok(())
    }
}
