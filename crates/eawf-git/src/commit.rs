//! Staging and committing named paths, leaving every other change in the
//! index and the working tree as it was.
//!
//! The commit of a worker Run's reported paths is made with plumbing
//! (`write-tree`, `commit-tree`, `update-ref`), and every git call of it
//! turns the file system monitor and the hook folder off, so it runs no
//! repository program in the caller's process: the hooks run in a jail
//! before it.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use eawf_model::keys::{BatchKey, TaskKey};
use eawf_model::rows::RepoPath;

use crate::run::{self, GitError};

/// The options each git call of a worker Run's commit starts with. A
/// repository may name a file system monitor program or a hook folder
/// inside the worktree, which the Run writes; these turn both off for the
/// call, whatever the configuration says.
const NO_REPOSITORY_PROGRAMS: [&str; 4] = ["-c", "core.fsmonitor=false", "-c", HOOKS_OFF];

/// A hook folder that holds no hook: the null device.
#[cfg(not(windows))]
const HOOKS_OFF: &str = "core.hooksPath=/dev/null";
#[cfg(windows)]
const HOOKS_OFF: &str = "core.hooksPath=NUL";

/// Returns `args` after `-c core.fsmonitor=false -c core.hooksPath=<null
/// device>`, so the git call they make runs no program the repository's
/// configuration names.
pub fn without_repository_programs<S: AsRef<OsStr>>(args: &[S]) -> Vec<OsString> {
    NO_REPOSITORY_PROGRAMS
        .iter()
        .map(OsString::from)
        .chain(args.iter().map(|arg| arg.as_ref().to_owned()))
        .collect()
}

/// The Batch and Task a worker Run's commit is made for, written as its
/// only trailers.
#[derive(Debug, Clone, Copy)]
pub struct Trailers<'a> {
    /// The Batch, written `Batch: <key>`.
    pub batch: &'a BatchKey,
    /// The Task, written `Task: <key>`.
    pub task: &'a TaskKey,
}

/// A commit made with [`commit_snapshot`].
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
    run::checked(root, &without_repository_programs(&["reset", "--quiet"]))?;
    let mut add: Vec<&str> = vec!["--literal-pathspecs", "add", "--"];
    add.extend(paths.iter().map(RepoPath::as_str));
    run::checked(root, &without_repository_programs(&add))?;
    let args = without_repository_programs(&["diff", "--cached", "--quiet"]);
    let diff = run::output(root, &args)?;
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
        &without_repository_programs(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]),
    )?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

/// The tree of a worktree's index and the branch head it is to be
/// committed on, both taken by [`snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The full hash of the tree, in the shared object store.
    pub tree: String,
    /// The full hash of the branch head.
    pub parent: String,
}

/// Writes the index of the worktree `root` as a tree and reads the head of
/// `branch`, the branch the worktree has checked out. Taken before any
/// repository program runs, the snapshot is what [`commit_snapshot`]
/// commits, so a later change to the worktree's index or HEAD does not
/// reach the commit.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when the index cannot be written as a tree or
/// `branch` names no commit.
pub fn snapshot(root: &Path, branch: &str) -> Result<Snapshot, GitError> {
    let tree = run::checked(root, &without_repository_programs(&["write-tree"]))?
        .trim()
        .to_owned();
    let branch = format!("refs/heads/{branch}^{{commit}}");
    let parent = run::checked(
        root,
        &without_repository_programs(&["rev-parse", "--verify", &branch]),
    )?
    .trim()
    .to_owned();
    Ok(Snapshot { tree, parent })
}

/// Commits the tree of `snapshot` on its parent and moves the branch
/// `refs/heads/<branch>` itself, never through HEAD, to the commit, only if
/// the branch still points at the parent. No git hook runs. The message is
/// `message`, then one paragraph holding exactly the `Batch:` and `Task:`
/// trailers of `trailers`. The author and committer are the repository's
/// configured identity.
///
/// Returns the commit and its tree.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when a step fails: the identity is missing, or the
/// branch moved after the snapshot.
pub fn commit_snapshot(
    root: &Path,
    branch: &str,
    snapshot: &Snapshot,
    message: &str,
    trailers: Trailers<'_>,
) -> Result<Committed, GitError> {
    let trailers = format!("Batch: {}\nTask: {}", trailers.batch, trailers.task);
    let sha = run::checked(
        root,
        &without_repository_programs(&[
            "commit-tree",
            &snapshot.tree,
            "-p",
            &snapshot.parent,
            "-m",
            message,
            "-m",
            &trailers,
        ]),
    )?
    .trim()
    .to_owned();
    let branch = format!("refs/heads/{branch}");
    run::checked(
        root,
        &without_repository_programs(&[
            "update-ref",
            "--no-deref",
            &branch,
            &sha,
            &snapshot.parent,
        ]),
    )?;
    Ok(Committed {
        sha,
        tree: snapshot.tree.clone(),
    })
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

    use eawf_layout::Repo;
    use eawf_model::rows::RepoPath;

    use super::{Trailers, commit_snapshot, object_dir, snapshot, stage_exactly};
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
        // git cannot add a linked worktree under a Windows `\\?\` path.
        let dir = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?).join("main");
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
    fn commit_snapshot_commits_the_index_with_exactly_one_batch_and_one_task_trailer() -> TestResult
    {
        let (_root, dir) = repository()?;
        let base = git(&dir, &["rev-parse", "HEAD"])?;
        fs::write(dir.join("new"), "new\n")?;
        fs::write(dir.join("kept"), "two\n")?;
        assert!(stage_exactly(&dir, &paths(&["new"])?)?);
        let (batch, task) = ("BAT-0001".parse()?, "ABC-0001".parse()?);

        let committed = commit_snapshot(
            &dir,
            "main",
            &snapshot(&dir, "main")?,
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
    fn commit_snapshot_ignores_an_index_and_head_changed_after_the_snapshot() -> TestResult {
        let (_root, dir) = repository()?;
        git(&dir, &["branch", "other"])?;
        fs::write(dir.join("new"), "new\n")?;
        assert!(stage_exactly(&dir, &paths(&["new"])?)?);
        let taken = snapshot(&dir, "main")?;
        fs::write(dir.join("kept"), "two\n")?;
        git(&dir, &["add", "kept"])?;
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/other"])?;
        let other = git(&dir, &["rev-parse", "refs/heads/other"])?;
        let (batch, task) = ("BAT-0001".parse()?, "ABC-0001".parse()?);
        let trailers = Trailers {
            batch: &batch,
            task: &task,
        };

        let committed = commit_snapshot(&dir, "main", &taken, "feat: add new", trailers)?;

        assert_eq!(
            git(&dir, &["rev-parse", "refs/heads/main"])?.trim(),
            committed.sha
        );
        assert_eq!(git(&dir, &["rev-parse", "refs/heads/other"])?, other);
        assert_eq!(
            git(
                &dir,
                &["show", "--name-only", "--format=", "refs/heads/main"]
            )?,
            "new\n"
        );
        Ok(())
    }

    #[test]
    fn commit_snapshot_refuses_a_branch_that_moved_after_the_snapshot() -> TestResult {
        let (_root, dir) = repository()?;
        fs::write(dir.join("new"), "new\n")?;
        assert!(stage_exactly(&dir, &paths(&["new"])?)?);
        let taken = snapshot(&dir, "main")?;
        git(&dir, &["commit", "--quiet", "--allow-empty", "-m", "moved"])?;
        let moved = git(&dir, &["rev-parse", "refs/heads/main"])?;
        let (batch, task) = ("BAT-0001".parse()?, "ABC-0001".parse()?);
        let trailers = Trailers {
            batch: &batch,
            task: &task,
        };

        let refused = commit_snapshot(&dir, "main", &taken, "feat: add new", trailers);

        assert!(
            matches!(refused, Err(GitError::Failed { .. })),
            "{refused:?}"
        );
        assert_eq!(git(&dir, &["rev-parse", "refs/heads/main"])?, moved);
        Ok(())
    }

    #[test]
    fn snapshot_and_object_dir_refuse_a_folder_outside_any_repository() -> TestResult {
        let root = tempfile::tempdir()?;
        let refused = snapshot(root.path(), "main");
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
