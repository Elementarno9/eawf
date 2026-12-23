//! The linked worktree of one Task: its branch, named after the branch the
//! main checkout has checked out, and its folder.

use std::path::{Path, PathBuf};

use eawf_model::keys::TaskKey;

use crate::repo;
use crate::run::{self, GitError};

/// The call printing the branch a tree has checked out; it exits 1 on a
/// detached head.
const HEAD_BRANCH: [&str; 4] = ["symbolic-ref", "--quiet", "--short", "HEAD"];

/// A linked worktree a Task's Run works in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWorktree {
    /// The worktree's folder.
    pub path: PathBuf,
    /// The branch checked out in it.
    pub branch: String,
    /// The worktree's own git directory,
    /// `<common git directory>/worktrees/<name>`; absolute.
    pub git_dir: PathBuf,
}

/// Why no Task worktree was made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorktreeError {
    /// The main checkout has no branch checked out, so the Task branch has
    /// nothing to be named after.
    #[error("the main checkout {} has no branch checked out", .main.display())]
    Detached {
        /// The main checkout.
        main: PathBuf,
    },
    /// The folder exists but is not a linked worktree of the repository.
    #[error("{} exists and is not a linked worktree", .path.display())]
    NotAWorktree {
        /// The folder.
        path: PathBuf,
    },
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
}

/// Returns the branch of `task` that starts from `base`, the branch the
/// Milestone works on: `<base>-<task key in lower case>`, as
/// `feature/eawf-v0.1-eawf-1182` for `feature/eawf-v0.1` and `EAWF-1182`.
#[must_use]
pub fn task_branch(base: &str, task: &TaskKey) -> String {
    format!("{base}-{}", task.as_str().to_lowercase())
}

/// Returns the worktree of `task` at `path`, adding it first when `path`
/// does not exist: on the new branch [`task_branch`] names from the branch
/// `main` has checked out, started at that branch's head. An existing
/// linked worktree at `path` is returned as it is, so a later Run of the
/// same Task works in the same tree.
///
/// `main` is the main checkout; `path` is the absolute folder of the
/// worktree, whose parent folders are created.
///
/// # Errors
///
/// Returns [`WorktreeError::Detached`] when `main` has no branch checked
/// out, [`WorktreeError::NotAWorktree`] when `path` exists but is not a
/// linked worktree, and [`WorktreeError::Git`] when git cannot be started
/// or `git worktree add` fails, as for a branch that exists already.
pub fn ensure(main: &Path, path: &Path, task: &TaskKey) -> Result<TaskWorktree, WorktreeError> {
    if !path.exists() {
        let head = run::output(main, HEAD_BRANCH)?;
        if head.status != Some(0) {
            return Err(WorktreeError::Detached {
                main: main.to_path_buf(),
            });
        }
        let branch = task_branch(head.stdout.trim(), task);
        // git creates the missing parent folders of the new worktree.
        let add: [&std::ffi::OsStr; 5] = [
            "worktree".as_ref(),
            "add".as_ref(),
            "-b".as_ref(),
            branch.as_ref(),
            path.as_os_str(),
        ];
        run::checked(main, &add)?;
    }
    let location = repo::locate(path)?
        .filter(repo::Location::linked)
        .ok_or_else(|| WorktreeError::NotAWorktree {
            path: path.to_path_buf(),
        })?;
    let branch = run::checked(path, &HEAD_BRANCH)?;
    Ok(TaskWorktree {
        path: path.to_path_buf(),
        branch: branch.trim().to_owned(),
        git_dir: location.git_dir,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use eawf_model::keys::TaskKey;

    use super::{WorktreeError, ensure, task_branch};

    type TestResult = Result<(), Box<dyn Error>>;

    fn git(dir: &Path, args: &[&str]) -> TestResult {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("git {} failed", args.join(" ")).into());
        }
        Ok(())
    }

    /// A repository on branch `branch` with one commit.
    fn repository(dir: &Path, branch: &str) -> TestResult {
        fs::create_dir_all(dir)?;
        git(
            dir,
            &["init", "--quiet", &format!("--initial-branch={branch}")],
        )?;
        git(dir, &["config", "user.name", "eawf fixture"])?;
        git(dir, &["config", "user.email", ""])?;
        fs::write(dir.join("file"), "one\n")?;
        git(dir, &["add", "file"])?;
        git(dir, &["commit", "--quiet", "-m", "one"])
    }

    #[test]
    fn task_branch_appends_the_lower_case_task_key_to_the_base() -> TestResult {
        let task: TaskKey = "EAWF-1182".parse()?;
        assert_eq!(
            task_branch("feature/eawf-v0.1", &task),
            "feature/eawf-v0.1-eawf-1182"
        );
        Ok(())
    }

    #[test]
    fn ensure_adds_the_task_branch_from_the_checked_out_branch_then_reuses_it() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = fs::canonicalize(root.path())?.join("main");
        repository(&main, "feature/abc-v0.1")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");

        let first = ensure(&main, &path, &task)?;
        assert_eq!(first.branch, "feature/abc-v0.1-abc-0001");
        assert_eq!(first.path, path);
        assert!(path.join("file").is_file());
        assert!(
            first
                .git_dir
                .starts_with(main.join(".git").join("worktrees"))
        );

        fs::write(path.join("work"), "kept\n")?;
        let again = ensure(&main, &path, &task)?;
        assert_eq!(again, first);
        assert!(path.join("work").is_file(), "the tree is reused as it is");
        Ok(())
    }

    #[test]
    fn ensure_refuses_a_detached_main_checkout_and_a_plain_folder() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = fs::canonicalize(root.path())?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;

        let plain = main.join("plain");
        fs::create_dir_all(&plain)?;
        assert!(matches!(
            ensure(&main, &plain, &task),
            Err(WorktreeError::NotAWorktree { .. })
        ));

        git(&main, &["checkout", "--quiet", "--detach"])?;
        assert!(matches!(
            ensure(&main, &main.join("tree"), &task),
            Err(WorktreeError::Detached { .. })
        ));
        Ok(())
    }
}
