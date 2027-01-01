//! Staging and committing named paths, leaving every other change in the
//! index and the working tree as it was.
//!
//! The commit of a worker Run's reported paths is made with plumbing
//! (`write-tree`, `commit-tree`, `update-ref`). Every git call of it is a
//! closed one, which runs no repository program in the caller's process, as
//! the hooks run in a jail before it, and is killed when it outlasts
//! [`CALL_LIMIT`], with [`GitError::TimedOut`].

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use eawf_model::keys::{BatchKey, TaskKey};
use eawf_model::rows::RepoPath;

use crate::closed;
use crate::run::{self, CALL_LIMIT, GitError};

/// The Batch and Task a worker Run's commit is made for, written as its
/// only trailers.
#[derive(Debug, Clone, Copy)]
pub struct Trailers<'a> {
    /// The Batch, written `Batch: <key>`.
    pub batch: &'a BatchKey,
    /// The Task, written `Task: <key>`.
    pub task: &'a TaskKey,
}

impl Trailers<'_> {
    /// Returns the text of the commit whose message before its trailers is
    /// `message`: that, then one paragraph holding exactly these trailers.
    #[must_use]
    pub fn on(&self, message: &str) -> String {
        let end = if message.ends_with('\n') { "" } else { "\n" };
        let Self { batch, task } = self;
        format!("{message}{end}\nBatch: {batch}\nTask: {task}\n")
    }
}

/// A commit made with [`commit_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The full hash of the commit.
    pub sha: String,
    /// The full hash of its tree.
    pub tree: String,
}

/// The entries of a worktree's git directory that say a rebase, a bisect or
/// a sequence of picks is under way. Hooks commonly check less, or nothing,
/// while one stands there.
const IN_PROGRESS: [&str; 9] = [
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "BISECT_LOG",
    "MERGE_HEAD",
    "MERGE_MSG",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
];

/// Why a worker Run's paths were not staged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StageError {
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// A path goes through a filter that runs a program, which may be a
    /// script of the worktree the Run changed.
    #[error(
        "{path} goes through the git filter {filter:?}, whose program the hub does not run on a worker's files"
    )]
    Filtered {
        /// The path, relative to the worktree.
        path: String,
        /// The filter driver's name.
        filter: String,
    },
    /// The worktree's git directory says an operation is under way.
    #[error("the worktree is in the middle of a git operation: {entry} is in its git directory")]
    InProgress {
        /// The entry that says so.
        entry: &'static str,
    },
}

/// Makes the index of the worktree `root` hold its HEAD with exactly
/// `paths` staged as the working tree has them, a deleted path as a
/// removal. Each path is taken literally, never as a pattern, and every
/// other change, staged or not, is left unstaged in the working tree.
///
/// The index is made anew: the Run can write the old one, and git trusts
/// what an index says of itself, so a forged one could commit content that
/// is neither in HEAD nor in `paths`. No filter driver runs, on any file.
///
/// Returns whether the index now differs from HEAD.
///
/// # Errors
///
/// Returns [`StageError::Filtered`] for a path whose filter would run a
/// program, by the attributes of the working tree or of HEAD,
/// [`StageError::InProgress`] when the worktree's git directory
/// says a rebase or the like is under way, and [`StageError::Git`] when git
/// cannot be started, a path is, holds or lies in a repository of its own,
/// or the reset or `git add` fails, as for a path that neither exists nor is
/// tracked, or one the ignore rules cover.
pub fn stage_exactly(root: &Path, paths: &[RepoPath]) -> Result<bool, StageError> {
    renew_index(root)?;
    refuse_operation(root)?;
    // `git add` refuses a deleted file whose folder is a link now.
    let gone = printed(
        root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=D",
        ],
    )?;
    let (gone, paths): (Vec<&str>, Vec<&str>) = paths
        .iter()
        .map(RepoPath::as_str)
        .partition(|path| gone.contains(path.as_bytes()));
    if let Some((path, filter)) = closed::filtered(root, &paths, CALL_LIMIT)? {
        return Err(StageError::Filtered { path, filter });
    }
    closed::remove(root, &gone, CALL_LIMIT)?;
    closed::add(root, &[], &paths, CALL_LIMIT)?;
    Ok(differs(root, &["diff", "--cached", "--quiet"])?)
}

/// Returns each path of the worktree `root` that differs from its HEAD, in
/// byte order, as the bytes git names it with: a tracked file that is changed
/// or gone, and a file git does not track. A renamed file is one that is gone
/// and a new one, an untracked repository inside the worktree is named as its
/// folder with a `/` at the end, and
/// a file the ignore rules cover does not count.
///
/// The index is made anew first, as [`renew_index`] does.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started, fails or does not end.
pub fn changed_paths(root: &Path) -> Result<Vec<Vec<u8>>, GitError> {
    renew_index(root)?;
    differing(root)
}

/// Makes the index of the worktree `root` anew from its HEAD, and changes no
/// file. The Run can write the old one, where a mark tells git to take a
/// changed file for unchanged. git puts the new one in its place at once, so
/// it is never empty, also when the hub stops in between.
///
/// # Errors
///
/// As [`changed_paths`].
pub fn renew_index(root: &Path) -> Result<(), GitError> {
    git(root, &["read-tree", "HEAD"])?;
    git(root, &["reset", "--quiet"])?;
    Ok(())
}

/// [`changed_paths`] against the tree `tree` in place of HEAD's: the index
/// holds `tree` afterwards.
///
/// # Errors
///
/// As [`changed_paths`].
pub fn changed_since(root: &Path, tree: &str) -> Result<Vec<Vec<u8>>, GitError> {
    git(root, &["read-tree", tree])?;
    git(root, &["reset", "--quiet", tree, "--", "."])?;
    differing(root)
}

/// Lists the paths of the worktree `root` that differ from its index.
///
/// # Errors
///
/// As [`changed_paths`].
fn differing(root: &Path) -> Result<Vec<Vec<u8>>, GitError> {
    let mut found = printed(root, &["diff", "--name-only", "-z", "--no-renames"])?;
    found.extend(printed(
        root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?);
    Ok(found.into_iter().collect())
}

/// Runs the git call `args`, which ends each name it prints with a NUL, in the
/// worktree `root` and returns the names.
///
/// # Errors
///
/// As [`changed_paths`].
pub(crate) fn printed(root: &Path, args: &[&str]) -> Result<BTreeSet<Vec<u8>>, GitError> {
    let output = closed::closed(root, args, CALL_LIMIT)?;
    if !output.status.success() {
        return Err(run::failed(args, &run::decoded(&output)));
    }
    let names = output.stdout.split(|byte| *byte == 0);
    Ok(names
        .filter(|name| !name.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// Runs the `git diff --quiet` call `args` in `root` and returns whether it
/// found a difference.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started, fails or does not end.
fn differs<S: AsRef<OsStr>>(root: &Path, args: &[S]) -> Result<bool, GitError> {
    let diff = run::decoded(&closed::closed(root, args, CALL_LIMIT)?);
    match diff.status {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        Some(_) | None => Err(run::failed(args, &diff)),
    }
}

/// Checks that the git directory of the worktree `root` names no operation
/// under way, once `git reset` removed what it clears by itself.
///
/// # Errors
///
/// Returns [`StageError::InProgress`] for the first entry found and
/// [`StageError::Git`] when git does not name its directory.
fn refuse_operation(root: &Path) -> Result<(), StageError> {
    let printed = git(root, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = Path::new(printed.trim_end_matches(['\r', '\n']));
    operation(git_dir).map_or(Ok(()), |entry| Err(StageError::InProgress { entry }))
}

/// Returns the entry of the git directory `git_dir` that says an operation is
/// under way in its worktree; `None` when none does.
pub(crate) fn operation(git_dir: &Path) -> Option<&'static str> {
    // A link that leads nowhere counts too.
    IN_PROGRESS
        .into_iter()
        .find(|entry| std::fs::symlink_metadata(git_dir.join(entry)).is_ok())
}

/// Returns the absolute folder of the object store the worktree `root`
/// writes to, shared by every worktree of its repository.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when `root` is not in a git repository.
pub fn object_dir(root: &Path) -> Result<PathBuf, GitError> {
    let path = git(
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
    let tree = git(root, &["write-tree"])?.trim().to_owned();
    let branch = format!("refs/heads/{branch}^{{commit}}");
    let parent = git(root, &["rev-parse", "--verify", &branch])?
        .trim()
        .to_owned();
    Ok(Snapshot { tree, parent })
}

/// Commits the tree of `snapshot` on its parent and moves the branch
/// `refs/heads/<branch>` itself, never through HEAD, to the commit, only if
/// the branch still points at the parent. No git hook runs. The text of the
/// commit is `text`, which ends with a line end, as [`Trailers::on`] returns
/// it. The author and committer are the repository's configured identity.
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
    text: &str,
) -> Result<Committed, GitError> {
    let sha = git(
        root,
        &[
            "commit-tree",
            &snapshot.tree,
            "-p",
            &snapshot.parent,
            "-m",
            text,
        ],
    )?
    .trim()
    .to_owned();
    let branch = format!("refs/heads/{branch}");
    git(
        root,
        &["update-ref", "--no-deref", &branch, &sha, &snapshot.parent],
    )?;
    Ok(Committed {
        sha,
        tree: snapshot.tree.clone(),
    })
}

/// What a commit holds, as [`read_commit`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents {
    /// The full hash of its tree.
    pub tree: String,
    /// The full hash of each parent, in order.
    pub parents: Vec<String>,
    /// Its text, as written.
    pub text: Vec<u8>,
}

/// Reads the commit `sha` in the repository of `main`, a checkout no Run
/// writes. The call starts no program but git: it prints the object as the
/// store holds it.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started, does not end or has no
/// commit `sha`.
pub fn read_commit(main: &Path, sha: &str) -> Result<Contents, GitError> {
    let args = ["cat-file", "commit", sha];
    let output = run::within(main, &args, CALL_LIMIT, None)?;
    if !output.status.success() {
        return Err(run::failed(&args, &run::decoded(&output)));
    }
    // An empty line ends the headers.
    let end = output
        .stdout
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .unwrap_or(output.stdout.len());
    let headers = String::from_utf8_lossy(&output.stdout[..end]);
    let named = |name: &str| -> Vec<String> {
        let values = headers.lines().filter_map(|line| line.strip_prefix(name));
        values.map(str::to_owned).collect()
    };
    Ok(Contents {
        tree: named("tree ").concat(),
        parents: named("parent "),
        text: output.stdout.get(end + 2..).unwrap_or_default().to_vec(),
    })
}

/// Runs the closed git call `args` on the worktree `root`, for at most
/// [`CALL_LIMIT`], and returns its standard output.
///
/// # Errors
///
/// As [`closed::checked`].
fn git<S: AsRef<OsStr>>(root: &Path, args: &[S]) -> Result<String, GitError> {
    closed::checked(root, args, CALL_LIMIT)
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

    use super::{
        Contents, StageError, Trailers, changed_paths, changed_since, commit_snapshot, differing,
        object_dir, read_commit, snapshot, stage_exactly,
    };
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
            matches!(refused, Err(StageError::Git(GitError::Failed { .. }))),
            "{refused:?}"
        );
        Ok(())
    }

    /// The names of `found` as text.
    fn named(found: Vec<Vec<u8>>) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(found
            .into_iter()
            .map(String::from_utf8)
            .collect::<Result<_, _>>()?)
    }

    #[test]
    fn changed_paths_name_each_side_of_a_rename_and_no_ignored_file() -> TestResult {
        let (_root, dir) = repository()?;
        assert!(changed_paths(&dir)?.is_empty());
        fs::write(dir.join(".git").join("info").join("exclude"), "*.log\n")?;
        fs::write(dir.join("a.log"), "ignored\n")?;
        fs::create_dir(dir.join("new"))?;
        fs::rename(dir.join("gone"), dir.join("new").join("a \u{e9}"))?;
        git(&dir, &["add", "--all"])?;
        fs::write(dir.join("kept"), "two\n")?;

        let found = named(changed_paths(&dir)?)?;

        assert_eq!(found, ["gone", "kept", "new/a \u{e9}"]);
        assert_eq!(git(&dir, &["diff", "--cached", "--name-only"])?, "");
        Ok(())
    }

    #[test]
    fn changed_paths_name_a_repository_inside_as_its_folder() -> TestResult {
        let (_root, dir) = repository()?;
        let inside = dir.join("inside");
        fs::create_dir(&inside)?;
        git(&inside, &["init", "--quiet"])?;
        fs::write(inside.join("file"), "one\n")?;

        assert_eq!(named(changed_paths(&dir)?)?, ["inside/"]);
        Ok(())
    }

    #[test]
    fn changed_since_a_tree_names_only_what_changed_after_it() -> TestResult {
        let (_root, dir) = repository()?;
        fs::write(dir.join("kept"), "two\n")?;
        fs::write(dir.join("new"), "new\n")?;
        assert!(stage_exactly(&dir, &paths(&["kept", "new"])?)?);
        let tree = snapshot(&dir, "main")?.tree;
        assert!(changed_since(&dir, &tree)?.is_empty());
        fs::write(dir.join("new"), "NEW\n")?;
        git(&dir, &["update-index", "--assume-unchanged", "new"])?;
        fs::write(dir.join("newer"), "newer\n")?;

        assert_eq!(named(changed_since(&dir, &tree)?)?, ["new", "newer"]);
        assert_eq!(git(&dir, &["write-tree"])?.trim(), tree);
        Ok(())
    }

    /// A hub can be stopped between the git calls that make the index anew, and
    /// with an empty one the next commit would delete every file.
    #[cfg(unix)]
    #[test]
    fn an_index_that_is_made_anew_is_never_empty() -> TestResult {
        for since in [None, Some("HEAD")] {
            let (_root, dir) = repository()?;
            git(&dir, &["rm", "--quiet", "--cached", "gone"])?;
            // The reset opens it once the first call is done, and waits.
            let attributes = dir.join(".gitattributes");
            let made = Command::new("mkfifo").arg(&attributes).status()?;
            assert!(made.success(), "{made}");
            let call = std::thread::spawn({
                let dir = dir.clone();
                move || since.map_or_else(|| changed_paths(&dir), |tree| changed_since(&dir, tree))
            });
            let opened = fs::OpenOptions::new().write(true).open(&attributes)?;

            let held = git(&dir, &["ls-files"])?;

            fs::remove_file(&attributes)?;
            drop(opened);
            let changed = call.join().map_err(|_| "the call panicked")??;
            assert!(changed.is_empty(), "{changed:?}");
            assert_eq!(held, "gone\nkept\n", "{since:?}");
        }
        Ok(())
    }

    /// Each of them can keep git from looking at a changed file.
    #[test]
    fn nothing_of_the_old_index_stays_in_one_made_anew() -> TestResult {
        let monitor = "core.fsmonitor=printf 'token\\0'; :";
        let spoils: [&[&[&str]]; 4] = [
            &[&["update-index", "--assume-unchanged", "kept"]],
            &[&["update-index", "--skip-worktree", "kept"]],
            &[
                &["update-index", "--split-index"],
                &["update-index", "--assume-unchanged", "kept"],
            ],
            &[
                &["-c", monitor, "update-index", "--fsmonitor"],
                &["-c", monitor, "update-index", "--fsmonitor-valid", "kept"],
            ],
        ];
        for (spoil, since) in spoils
            .iter()
            .flat_map(|spoil| [(spoil, None), (spoil, Some("HEAD"))])
        {
            let (_root, dir) = repository()?;
            for args in *spoil {
                git(&dir, args)?;
            }
            let marks = ["-c", monitor, "ls-files", "-v", "-f"];
            let plain = "H gone\nH kept\n";
            assert_ne!(git(&dir, &marks)?, plain, "{spoil:?}");
            fs::write(dir.join("kept"), "two\n")?;

            let changed =
                since.map_or_else(|| changed_paths(&dir), |tree| changed_since(&dir, tree))?;

            assert_eq!(named(changed)?, ["kept"], "{spoil:?} {since:?}");
            assert_eq!(git(&dir, &["ls-files", "-v", "-f"])?, plain, "{spoil:?}");
            let shared = git(&dir, &["rev-parse", "--shared-index-path"])?;
            assert_eq!(shared, "", "{spoil:?}");
        }
        Ok(())
    }

    #[test]
    fn a_broken_index_is_made_anew_and_one_without_a_commit_is_kept() -> TestResult {
        for since in [None, Some("HEAD")] {
            let (_root, dir) = repository()?;
            let call =
                || since.map_or_else(|| changed_paths(&dir), |tree| changed_since(&dir, tree));
            let index = dir.join(".git").join("index");
            let mut cut = fs::read(&index)?;
            cut.truncate(60);
            for broken in [&b"no index"[..], &cut, b""] {
                fs::write(&index, broken)?;
                assert!(call()?.is_empty(), "{since:?}");
                assert_eq!(git(&dir, &["ls-files"])?, "gone\nkept\n", "{since:?}");
            }
            fs::remove_file(&index)?;
            assert!(call()?.is_empty(), "{since:?}");

            fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/none\n")?;
            let refused = call();
            assert!(
                matches!(refused, Err(GitError::Failed { .. })),
                "{refused:?}"
            );
            assert_eq!(git(&dir, &["ls-files"])?, "gone\nkept\n", "{since:?}");
        }
        Ok(())
    }

    #[test]
    fn changed_paths_and_commits_of_no_repository_are_refused() -> TestResult {
        let root = tempfile::tempdir()?;
        for refused in [
            changed_paths(root.path()).err(),
            changed_since(root.path(), "HEAD").err(),
            read_commit(root.path(), "HEAD").err(),
        ] {
            assert!(
                matches!(refused, Some(GitError::Failed { .. })),
                "{refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn trailers_follow_a_message_with_or_without_a_line_end() -> TestResult {
        let trailers = Trailers {
            batch: &"BAT-0001".parse()?,
            task: &"ABC-0001".parse()?,
        };
        for message in ["a", "a\n"] {
            let text = trailers.on(message);
            assert_eq!(text, "a\n\nBatch: BAT-0001\nTask: ABC-0001\n");
        }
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
        let text = Trailers {
            batch: &"BAT-0001".parse()?,
            task: &"ABC-0001".parse()?,
        }
        .on("feat: add new\n\nTask: ABC-0009 in the body is no trailer.");

        let committed = commit_snapshot(&dir, "main", &snapshot(&dir, "main")?, &text)?;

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
        assert_eq!(
            read_commit(&dir, &committed.sha)?,
            Contents {
                tree: committed.tree,
                parents: vec![base.trim().to_owned()],
                text: text.into_bytes(),
            }
        );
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

        let committed = commit_snapshot(&dir, "main", &taken, "feat: add new\n")?;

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

        let refused = commit_snapshot(&dir, "main", &taken, "feat: add new\n");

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

    /// Gives the repository `dir` a filter `mark` that leaves `marker`
    /// behind when it runs, for every file named `*.held`, one of them
    /// tracked.
    fn marking_filter(dir: &Path, marker: &Path, setting: &str) -> Result<(), Box<dyn Error>> {
        fs::write(dir.join(".gitattributes"), "*.held filter=mark\n")?;
        fs::write(dir.join("tracked.held"), "one\n")?;
        git(dir, &["add", ".gitattributes", "tracked.held"])?;
        git(dir, &["commit", "--quiet", "-m", "held"])?;
        let program = format!("echo ran >> '{}'; cat", marker.display());
        git(
            dir,
            &["config", &format!("filter.mark.{setting}"), &program],
        )?;
        git(dir, &["config", "filter.mark.required", "true"])?;
        Ok(())
    }

    #[test]
    fn stage_exactly_refuses_a_path_whose_filter_runs_a_program_and_runs_none() -> TestResult {
        for setting in ["clean", "process"] {
            let (root, dir) = repository()?;
            let marker = root.path().join("filter-ran");
            marking_filter(&dir, &marker, setting)?;
            fs::create_dir(dir.join("folder"))?;
            fs::write(dir.join("folder").join("new.held"), "new\n")?;

            let refused = stage_exactly(&dir, &paths(&["folder"])?);

            assert_eq!(
                refused,
                Err(StageError::Filtered {
                    path: "folder/new.held".to_owned(),
                    filter: "mark".to_owned(),
                })
            );
            assert!(!marker.exists(), "{setting} ran");
        }
        Ok(())
    }

    #[test]
    fn stage_exactly_runs_no_filter_on_a_changed_path_it_is_not_given() -> TestResult {
        let (root, dir) = repository()?;
        let marker = root.path().join("filter-ran");
        marking_filter(&dir, &marker, "clean")?;
        fs::write(dir.join("tracked.held"), "two\n")?;
        fs::write(dir.join("kept"), "two\n")?;

        assert!(stage_exactly(&dir, &paths(&["kept"])?)?);
        assert_eq!(differing(&dir)?, [b"tracked.held"]);

        assert!(!marker.exists(), "the filter ran");
        assert_eq!(git(&dir, &["diff", "--cached", "--name-only"])?, "kept\n");
        Ok(())
    }

    #[test]
    fn stage_exactly_stages_the_removal_of_a_path_with_a_filter() -> TestResult {
        let (root, dir) = repository()?;
        let marker = root.path().join("filter-ran");
        marking_filter(&dir, &marker, "clean")?;
        fs::remove_file(dir.join("tracked.held"))?;

        assert!(stage_exactly(&dir, &paths(&["tracked.held"])?)?);
        assert!(!marker.exists(), "the filter ran");
        Ok(())
    }

    /// The link leads to a file with the name of a deleted one.
    #[cfg(unix)]
    #[test]
    fn stage_exactly_stages_a_folder_that_became_a_link() -> TestResult {
        let (root, dir) = repository()?;
        fs::create_dir(dir.join("folder"))?;
        for file in ["one", "two"] {
            fs::write(dir.join("folder").join(file), "text\n")?;
        }
        git(&dir, &["add", "folder"])?;
        git(&dir, &["commit", "--quiet", "-m", "folder"])?;
        fs::remove_dir_all(dir.join("folder"))?;
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        fs::write(target.join("one"), "text\n")?;
        std::os::unix::fs::symlink(&target, dir.join("folder"))?;

        // The deletions alone leave the link out.
        assert!(stage_exactly(&dir, &paths(&["folder/one", "folder/two"])?)?);
        let staged = ["diff", "--cached", "--no-renames", "--name-status"];
        assert_eq!(git(&dir, &staged)?, "D\tfolder/one\nD\tfolder/two\n");
        assert!(stage_exactly(
            &dir,
            &paths(&["folder", "folder/one", "folder/two"])?
        )?);
        assert_eq!(
            git(&dir, &staged)?,
            "A\tfolder\nD\tfolder/one\nD\tfolder/two\n"
        );
        Ok(())
    }

    /// The index names, in its cached trees, a tree of an older commit for a
    /// folder whose entries are HEAD's.
    #[test]
    fn stage_exactly_commits_nothing_a_forged_index_names() -> TestResult {
        let (_root, dir) = repository()?;
        let held = dir.join("folder").join("file");
        fs::create_dir(dir.join("folder"))?;
        for (text, subject) in [("old\n", "old"), ("new\n", "new")] {
            fs::write(&held, text)?;
            git(&dir, &["add", "folder"])?;
            git(&dir, &["commit", "--quiet", "-m", subject])?;
        }
        let id = |name: &str| -> Result<Vec<u8>, Box<dyn Error>> {
            let hex = git(&dir, &["rev-parse", name])?;
            Ok(hex
                .trim()
                .as_bytes()
                .chunks(2)
                .map(|pair| u8::from_str_radix(&String::from_utf8_lossy(pair), 16))
                .collect::<Result<_, _>>()?)
        };
        let (old, new) = (id("HEAD^:folder")?, id("HEAD:folder")?);
        // git checks no trailing hash of all zeros.
        git(&dir, &["config", "index.skipHash", "true"])?;
        git(&dir, &["read-tree", "HEAD"])?;
        let file = dir.join(".git").join("index");
        let mut index = fs::read(&file)?;
        let at = index
            .windows(new.len())
            .position(|window| window == new)
            .ok_or("the index caches no tree of the folder")?;
        index[at..at + old.len()].copy_from_slice(&old);
        fs::write(&file, index)?;
        // A changed entry makes git build the root anew from its folders.
        fs::write(dir.join("kept"), "two\n")?;
        git(&dir, &["add", "kept"])?;
        assert_eq!(
            git(
                &dir,
                &[
                    "show",
                    &format!("{}:folder/file", git(&dir, &["write-tree"])?.trim())
                ]
            )?,
            "old\n",
            "git trusts the forged index"
        );

        assert!(stage_exactly(&dir, &paths(&["kept"])?)?);

        let tree = snapshot(&dir, "main")?.tree;
        assert_eq!(
            git(&dir, &["show", &format!("{tree}:folder/file")])?,
            "new\n"
        );
        Ok(())
    }

    #[test]
    fn stage_exactly_refuses_a_worktree_with_an_operation_under_way() -> TestResult {
        let (_root, dir) = repository()?;
        fs::write(dir.join("kept"), "two\n")?;
        let entry = dir.join(".git").join("rebase-merge");
        fs::create_dir(&entry)?;
        assert_eq!(
            stage_exactly(&dir, &paths(&["kept"])?),
            Err(StageError::InProgress {
                entry: "rebase-merge",
            })
        );
        fs::remove_dir(&entry)?;
        // The reset itself clears a merge.
        let head = git(&dir, &["rev-parse", "HEAD"])?;
        fs::write(dir.join(".git").join("MERGE_HEAD"), head)?;
        assert!(stage_exactly(&dir, &paths(&["kept"])?)?);
        assert!(!dir.join(".git").join("MERGE_HEAD").exists());
        Ok(())
    }
}
