//! The linked worktree of one Task: its branch, named after the branch the
//! main checkout has checked out, and its folder.

use std::fs;
use std::path::{Path, PathBuf};

use eawf_model::keys::TaskKey;

use crate::repo;
use crate::run::{self, GitError};

/// The call printing the branch a tree has checked out; it exits 1 on a
/// detached head.
const HEAD_BRANCH: [&str; 4] = ["symbolic-ref", "--quiet", "--short", "HEAD"];

/// The admin entry's file naming the shared git directory.
const COMMONDIR: &str = "commondir";

/// The admin entry's file naming the worktree's `.git` file.
const GITDIR: &str = "gitdir";

/// The admin entry's per-worktree configuration.
const CONFIG_WORKTREE: &str = "config.worktree";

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
    /// A pointer file of the worktree no longer names the worktree's own
    /// git directory, the shared one or its branch, so git run on the
    /// worktree could read a configuration the Run wrote.
    #[error("{} does not point where the Task worktree's git does", .file.display())]
    Redirected {
        /// The pointer file that changed.
        file: PathBuf,
    },
    /// The empty per-worktree configuration could not be created.
    #[error("cannot create {}: {detail}", .file.display())]
    Write {
        /// The file.
        file: PathBuf,
        /// The operating system's message.
        detail: String,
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

/// Returns the worktree of `task` at `path` on the branch [`task_branch`]
/// names from the branch `main` has checked out, adding it first when
/// `path` does not exist, started at that branch's head. An existing
/// linked worktree at `path` is reused, so a later Run of the same Task
/// works in the same tree. Either way its admin entry holds a
/// `config.worktree`, created empty when absent, and its pointer files
/// pass [`verify_pointers`].
///
/// `main` is the main checkout; `path` is the absolute folder of the
/// worktree, whose parent folders are created.
///
/// # Errors
///
/// Returns [`WorktreeError::Detached`] when `main` has no branch checked
/// out, [`WorktreeError::NotAWorktree`] when `path` exists but is not a
/// linked worktree, [`WorktreeError::Write`] when `config.worktree` cannot
/// be created, [`WorktreeError::Redirected`] when a pointer file of the
/// worktree, its HEAD among them, does not hold, and [`WorktreeError::Git`]
/// when git cannot be started or `git worktree add` fails, as for a branch
/// that exists already.
pub fn ensure(main: &Path, path: &Path, task: &TaskKey) -> Result<TaskWorktree, WorktreeError> {
    // The branch is always named from the main checkout's, never read from
    // the worktree's HEAD, which a Run can rewrite.
    let head = run::output(main, HEAD_BRANCH)?;
    if head.status != Some(0) {
        return Err(WorktreeError::Detached {
            main: main.to_path_buf(),
        });
    }
    let branch = task_branch(head.stdout.trim(), task);
    if !path.exists() {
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
    // The jail binds every pointer file read-only, so each must exist; git
    // reads an empty per-worktree configuration as none.
    let config = location.git_dir.join(CONFIG_WORKTREE);
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&config)
        .map_err(|error| WorktreeError::Write {
            file: config,
            detail: error.to_string(),
        })?;
    let tree = TaskWorktree {
        path: path.to_path_buf(),
        branch,
        git_dir: location.git_dir,
    };
    verify_pointers(&tree, main)?;
    Ok(tree)
}

/// Checks that the pointer files of `tree`, a Task worktree of the main
/// checkout `main`, still point where [`ensure`] found them: its `.git`
/// file names its git directory, whose `commondir` names `<main>/.git`
/// and whose `gitdir` names that `.git` file, each resolved as git
/// resolves it and compared with links resolved; its `config.worktree` is
/// empty; and its `HEAD` names the Task branch. A Run that rewrote one
/// could make git run on the worktree read a configuration it wrote.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming the first pointer file
/// that does not hold or cannot be read.
pub fn verify_pointers(tree: &TaskWorktree, main: &Path) -> Result<(), WorktreeError> {
    let dot_git = tree.path.join(".git");
    let named = pointer(&dot_git)?;
    let named = named
        .strip_prefix("gitdir: ")
        .ok_or_else(|| redirected(&dot_git))?;
    resolves_to(&dot_git, &tree.path, named, &tree.git_dir)?;
    let commondir = tree.git_dir.join(COMMONDIR);
    resolves_to(
        &commondir,
        &tree.git_dir,
        &pointer(&commondir)?,
        &main.join(".git"),
    )?;
    let gitdir = tree.git_dir.join(GITDIR);
    resolves_to(&gitdir, &tree.git_dir, &pointer(&gitdir)?, &dot_git)?;
    let config = tree.git_dir.join(CONFIG_WORKTREE);
    if !fs::read(&config).is_ok_and(|bytes| bytes.is_empty()) {
        return Err(redirected(&config));
    }
    let head = tree.git_dir.join("HEAD");
    if pointer(&head)? != format!("ref: refs/heads/{}", tree.branch) {
        return Err(redirected(&head));
    }
    Ok(())
}

/// Returns the text of the pointer file `file` without its line end, as
/// git reads it.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming `file` when it cannot be
/// read as text.
fn pointer(file: &Path) -> Result<String, WorktreeError> {
    let text = fs::read_to_string(file).map_err(|_| redirected(file))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

/// Checks that `named`, the path the pointer file `file` holds, relative
/// to `base` unless absolute, is `want` once links are resolved.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming `file` when either path
/// does not resolve or they differ.
fn resolves_to(file: &Path, base: &Path, named: &str, want: &Path) -> Result<(), WorktreeError> {
    match (fs::canonicalize(base.join(named)), fs::canonicalize(want)) {
        (Ok(named), Ok(want)) if named == want => Ok(()),
        _ => Err(redirected(file)),
    }
}

fn redirected(file: &Path) -> WorktreeError {
    WorktreeError::Redirected {
        file: file.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use eawf_layout::Repo;
    use eawf_model::keys::TaskKey;

    use super::{TaskWorktree, WorktreeError, ensure, task_branch, verify_pointers};

    type TestResult = Result<(), Box<dyn Error>>;

    /// The canonical path of the temporary folder `root`, without the
    /// Windows `\\?\` prefix, under which git cannot add a linked worktree.
    fn plain_root(root: &tempfile::TempDir) -> std::io::Result<PathBuf> {
        fs::canonicalize(root.path()).map(Repo::without_verbatim_prefix)
    }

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
        let main = plain_root(&root)?.join("main");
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
        let main = plain_root(&root)?.join("main");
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

    /// A main checkout with the Task worktree of `ABC-0001` made by
    /// [`ensure`], and a second linked worktree a Run could point at.
    fn trees() -> Result<(tempfile::TempDir, PathBuf, TaskWorktree, TaskWorktree), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let tree = ensure(
            &main,
            &main.join("trees").join("abc-0001"),
            &"ABC-0001".parse()?,
        )?;
        let other = ensure(
            &main,
            &main.join("trees").join("abc-0002"),
            &"ABC-0002".parse()?,
        )?;
        Ok((root, main, tree, other))
    }

    /// Asserts that [`verify_pointers`] refuses `tree` naming `file`.
    fn refused(tree: &TaskWorktree, main: &Path, file: &Path) -> TestResult {
        let verdict = verify_pointers(tree, main);
        assert!(
            matches!(&verdict, Err(WorktreeError::Redirected { file: named }) if named == file),
            "{verdict:?}"
        );
        Ok(())
    }

    #[test]
    fn verify_pointers_accepts_a_fresh_task_worktree() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let config = tree.git_dir.join("config.worktree");
        assert_eq!(
            fs::read(&config)?,
            b"",
            "ensure leaves an empty config.worktree"
        );
        verify_pointers(&tree, &main)?;
        let again = ensure(&main, &tree.path, &"ABC-0001".parse()?)?;
        verify_pointers(&again, &main)?;
        Ok(())
    }

    #[test]
    fn ensure_refuses_a_reused_worktree_whose_head_names_another_branch() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let head = tree.git_dir.join("HEAD");
        fs::write(&head, "ref: refs/heads/main\n")?;
        let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);
        assert!(
            matches!(&again, Err(WorktreeError::Redirected { file }) if *file == head),
            "{again:?}"
        );
        Ok(())
    }

    #[test]
    fn verify_pointers_refuses_a_rewritten_dot_git_file() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        let dot_git = tree.path.join(".git");
        fs::write(&dot_git, format!("gitdir: {}\n", other.git_dir.display()))?;
        refused(&tree, &main, &dot_git)
    }

    #[test]
    fn verify_pointers_refuses_a_rewritten_commondir() -> TestResult {
        let (root, main, tree, _other) = trees()?;
        let elsewhere = plain_root(&root)?.join("elsewhere");
        repository(&elsewhere, "main")?;
        let commondir = tree.git_dir.join("commondir");
        fs::write(
            &commondir,
            format!("{}\n", elsewhere.join(".git").display()),
        )?;
        refused(&tree, &main, &commondir)
    }

    #[test]
    fn verify_pointers_refuses_a_rewritten_gitdir() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        let gitdir = tree.git_dir.join("gitdir");
        fs::write(&gitdir, format!("{}\n", other.path.join(".git").display()))?;
        refused(&tree, &main, &gitdir)
    }

    #[test]
    fn verify_pointers_refuses_a_non_empty_config_worktree() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let config = tree.git_dir.join("config.worktree");
        fs::write(&config, "[core]\n\thooksPath = /tmp/hooks\n")?;
        refused(&tree, &main, &config)
    }

    #[test]
    fn verify_pointers_refuses_a_head_off_the_task_branch() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let head = tree.git_dir.join("HEAD");
        fs::write(&head, "ref: refs/heads/main\n")?;
        refused(&tree, &main, &head)?;
        let sha = fs::read_to_string(main.join(".git").join("refs/heads/main"))?;
        fs::write(&head, sha)?;
        refused(&tree, &main, &head)
    }
}
