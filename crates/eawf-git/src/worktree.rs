//! The linked worktree of one Task: its branch, named after the branch the
//! main checkout had checked out when the worktree was made, and its folder.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eawf_layout::Repo;
use eawf_model::keys::TaskKey;
use eawf_platform::read;

use crate::closed;
use crate::hold;
use crate::repo;
use crate::run::{self, GitError};

/// The call printing the branch a tree has checked out, by its full name; it
/// exits 1 on a detached head.
const HEAD_BRANCH: [&str; 3] = ["symbolic-ref", "--quiet", "HEAD"];

/// The admin entry's file naming the shared git directory.
const COMMONDIR: &str = "commondir";

/// The admin entry's file naming the worktree's `.git` file.
const GITDIR: &str = "gitdir";

/// The admin entry's per-worktree configuration.
const CONFIG_WORKTREE: &str = "config.worktree";

/// The section of the main checkout's git configuration that records the
/// branch each Task worktree was made on, by the lower-case Task key. No Run
/// can write it.
const RECORD: &str = "eawf-worktree";

/// The recorded value naming the branch the worktree was made on.
const BRANCH: &str = "branch";

/// The recorded value that stands while `git worktree add` makes the
/// worktree: the commit its branch starts at.
const STARTED: &str = "started";

/// The admin entry's file that keeps a worktree from being pruned and says
/// why. git writes it before anything else of a new worktree.
const LOCKED: &str = "locked";

/// The file naming what a worktree has checked out.
const HEAD: &str = "HEAD";

/// The file `git worktree add` opens in the git directory of every other
/// worktree with no branch checked out that has a `BISECT_LOG`. Of any other
/// worktree it opens the pointer files, the [`HEAD`] and the reference that
/// one names.
const BISECT_START: &str = "BISECT_START";

/// The folders in which it opens [`READ_IN_REBASE`] where the worktree has
/// no branch checked out.
const REBASES: [&str; 2] = ["rebase-merge", "rebase-apply"];

/// The files it opens in a folder of [`REBASES`].
const READ_IN_REBASE: [&str; 2] = ["head-name", "onto"];

/// The folder of the branches among the references.
const HEADS: &str = "refs/heads/";

/// The longest pointer file a worktree has: a path and a line end.
const POINTER_MAX: u64 = 64 * 1024;

/// What the name of a file ends in that was set aside, as it would have held
/// up the git of another worktree.
#[cfg(unix)]
const QUARANTINED: &str = ".quarantined";

/// The most characters of a changed pointer file an error quotes.
pub const FOUND_CHARS: usize = 200;

/// What git writes before the name of a branch in a HEAD.
const BRANCH_REF: &str = "ref: refs/heads/";

/// How long the git of an earlier hub on a worktree may take to end.
const HELD_WAIT: Duration = Duration::from_secs(5);

/// What a file git opens in a worktree's git directory must be.
const REGULAR: &str = "a regular file";

/// The folder of a git directory that holds its hooks, which git runs and
/// never reads.
const HOOKS: &str = "hooks";

/// How long `git worktree add` may take, which checks out the whole tree.
pub const ADD_LIMIT: Duration = Duration::from_secs(10 * 60);

/// What one call of [`ensure`] at a time works on, each with its main
/// checkout: a Task, for its worktree, and [`ADDING`].
static BUSY: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

/// The name in [`BUSY`] of adding a worktree, which no Task has. Who writes
/// the repository's configuration takes this place too: git refuses a second
/// writer instead of waiting for the first, and Windows refuses the file to
/// the programs `git worktree add` starts while it is replaced.
const ADDING: &str = "git worktree add";

/// Told whenever a name leaves [`BUSY`].
static FREED: Condvar = Condvar::new();

/// The place of one name in [`BUSY`], given up when dropped.
struct Alone((PathBuf, String));

impl Alone {
    /// Waits until no other call of this process works on `name`, a Task or
    /// [`ADDING`], in the repository of `main`, and takes its place.
    fn with(main: &Path, name: &str) -> Self {
        let main = fs::canonicalize(main).unwrap_or_else(|_| main.to_path_buf());
        let key = (main, name.to_owned());
        let busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        FREED
            .wait_while(busy, |busy| busy.contains(&key))
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        Self(key)
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        BUSY.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        FREED.notify_all();
    }
}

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
    /// The branch the Task branch starts from is gone or has no commit yet.
    #[error("the branch {base}, from which the worktree would start, is gone or has no commit")]
    NoCommit {
        /// The branch.
        base: String,
    },
    /// There is no worktree of the Task, but a branch with the name of the
    /// one it would be made on.
    #[error(
        "a branch named '{branch}' already exists and has no Task worktree; rename or delete it, then dispatch the Task again"
    )]
    BranchExists {
        /// The branch.
        branch: String,
    },
    /// git made the worktree and said so, but not at the commit it was to
    /// start at.
    #[error("the new worktree {} is not at its start commit {commit}: {found}", .path.display())]
    NotAtStart {
        /// The worktree's folder.
        path: PathBuf,
        /// The commit.
        commit: String,
        /// Where it is, or why git cannot say.
        found: String,
    },
    /// The worktree was not made, and what the call left of it could not be
    /// removed.
    #[error("{failed}; what was made of the worktree {} is left, as it cannot be removed: {left}", .path.display())]
    NotCleared {
        /// The worktree's folder.
        path: PathBuf,
        /// Why the worktree was not made.
        failed: Box<WorktreeError>,
        /// Why it could not be removed.
        left: Box<WorktreeError>,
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
    #[error("{} does not point where the Task worktree's git does: expected {expected}, found {found}", .file.display())]
    Redirected {
        /// The pointer file that changed.
        file: PathBuf,
        /// What the file must name: `branch <name>` for a HEAD.
        expected: String,
        /// What it names, or why it cannot be read, on one line cut at
        /// [`FOUND_CHARS`] characters, as a Run may have written it.
        found: String,
    },
    /// The worktree was not made to its end, and what stands there could
    /// not be removed.
    #[error("the worktree {} was not made to its end and cannot be removed: {detail}", .path.display())]
    Unfinished {
        /// The worktree's folder.
        path: PathBuf,
        /// The operating system's message.
        detail: String,
    },
    /// A git an earlier hub started still works on the worktree.
    #[error("a git that an earlier hub started still works on the worktree {}; end it, or wait until it is done", .path.display())]
    Held {
        /// The worktree's folder.
        path: PathBuf,
    },
    /// This process keeps the worktree to itself, with [`crate::hold`].
    #[error(
        "this hub is still resetting the worktree of {task}; dispatch it again once that is done"
    )]
    Resetting {
        /// The worktree's Task.
        task: String,
    },
    /// The worktree was left for the operator, by [`leave`].
    #[error("{why}")]
    Left {
        /// The worktree's folder.
        path: PathBuf,
        /// Why it was, and how to hand it back.
        why: String,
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

/// Returns the file that says why the worktree `path` was left, which no Run
/// sees.
fn left_file(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".left");
    path.with_file_name(name)
}

/// Says how the operator hands the worktree `path` back once [`leave`] was
/// called on it.
#[must_use]
pub fn take_up_hint(path: &Path) -> String {
    format!(
        "correct the worktree {}, then remove {} and dispatch the Task again; uncommitted work left in the worktree goes into that Run",
        path.display(),
        left_file(path).display()
    )
}

/// Leaves the worktree `path` for the operator, or until [`take_up`]:
/// [`ensure`] refuses it from now on and says `why`, and how to hand it back.
///
/// # Errors
///
/// Returns the file system's error.
pub fn leave(path: &Path, why: &str) -> io::Result<()> {
    fs::write(left_file(path), format!("{why}; {}", take_up_hint(path)))
}

/// Lets [`ensure`] return the worktree `path` again after [`leave`].
///
/// # Errors
///
/// Returns the file system's error; a worktree that was not left is none.
pub fn take_up(path: &Path) -> io::Result<()> {
    match fs::remove_file(left_file(path)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Returns the branch of `task` that starts from `base`, the branch the
/// Milestone works on: `<base>-<task key in lower case>`, as
/// `feature/eawf-v0.1-eawf-1182` for `feature/eawf-v0.1` and `EAWF-1182`.
#[must_use]
pub fn task_branch(base: &str, task: &TaskKey) -> String {
    format!("{base}-{}", task.as_str().to_lowercase())
}

/// Returns the full name of the branch that [`task_branch`] named `branch`,
/// the one of `task`, after.
fn base(branch: &str, task: &TaskKey) -> String {
    let suffix = format!("-{}", task.as_str().to_lowercase());
    format!("{HEADS}{}", branch.strip_suffix(&suffix).unwrap_or(branch))
}

/// Returns the worktree of `task` at `path`, adding it first when `path`
/// does not exist or an earlier call did not finish it, which is removed
/// then: on the branch [`task_branch`] names from the branch
/// `main` has checked out, started at that branch's head. An existing
/// linked worktree at `path` is reused on the branch recorded when it was
/// made, whatever `main` has checked out since, so a later Run of the same
/// Task works in the same tree. No filter runs when it is added, so a file
/// with one, as Git LFS sets up, stands there as the store holds it. One with no record, as an earlier version
/// made it, must be on the branch `main` names now, which is then recorded.
/// Either way its admin entry holds a
/// `config.worktree`, created empty when absent, and its pointer files
/// pass [`verify_pointers`]. Calls for one Task wait for each other.
///
/// No git may work on it any more, so one an earlier hub started is waited
/// for, and nothing is touched when it does not end.
///
/// `main` is the main checkout; `path` is the absolute folder of the
/// worktree, whose parent folders are created.
///
/// # Errors
///
/// Returns [`WorktreeError::Detached`] when the branch must be named from
/// `main` and `main` has no branch checked out, [`WorktreeError::NoCommit`]
/// when that branch has no commit or is gone before the worktree is made,
/// [`WorktreeError::BranchExists`] when the Task branch is there without its
/// worktree, [`WorktreeError::NotAtStart`] when git made the worktree
/// elsewhere than at the commit of its base, [`WorktreeError::NotCleared`]
/// when a worktree that was not made cannot be removed again,
/// [`WorktreeError::NotAWorktree`] when `path` exists but is not a
/// linked worktree, [`WorktreeError::Held`] when a git of an earlier hub is
/// still at work on it, [`WorktreeError::Resetting`] when this process holds
/// it, [`WorktreeError::Left`] when it was left for the operator,
/// [`WorktreeError::Unfinished`] when an unfinished one cannot be removed or
/// has lost its lock, [`WorktreeError::Write`] when `config.worktree` cannot
/// be created, [`WorktreeError::Redirected`] when a pointer file of the
/// worktree, its HEAD among them, does not hold, a file git opens for the
/// worktree is no regular file or, before a worktree is added, a file of
/// another Task's that would hold git up cannot be set aside, and
/// [`WorktreeError::Git`] when git cannot be started or does not end, cannot
/// read a branch or its commit, cannot record the branch or fails to make the
/// worktree. What a failed call made is removed, now or by the next one.
pub fn ensure(main: &Path, path: &Path, task: &TaskKey) -> Result<TaskWorktree, WorktreeError> {
    let was_there = path.exists();
    let tree = ensure_left(main, path, task)?;
    let file = left_file(path);
    if fs::symlink_metadata(&file).is_err() {
        return Ok(tree);
    }
    if was_there {
        let why = read::regular_file(&file, POINTER_MAX).map_or_else(
            |error| {
                format!(
                    "the worktree was left, and why cannot be read: {error}; {}",
                    take_up_hint(path)
                )
            },
            |why| String::from_utf8_lossy(&why).into_owned(),
        );
        return Err(WorktreeError::Left {
            path: path.to_path_buf(),
            why,
        });
    }
    // It was said of the worktree the operator removed.
    take_up(path).map_err(|error| WorktreeError::Write {
        file,
        detail: error.to_string(),
    })?;
    Ok(tree)
}

/// [`ensure`], also for a worktree that was left, for the caller that brings
/// it to a known state.
///
/// # Errors
///
/// As [`ensure`] but for [`WorktreeError::Left`].
pub fn ensure_left(
    main: &Path,
    path: &Path,
    task: &TaskKey,
) -> Result<TaskWorktree, WorktreeError> {
    ensure_within(main, path, task, ADD_LIMIT)
}

/// [`ensure`], whose `git worktree add` may take `limit`.
///
/// # Errors
///
/// As [`ensure`].
fn ensure_within(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    limit: Duration,
) -> Result<TaskWorktree, WorktreeError> {
    // The Task's place in this process comes first, then the lock of the
    // worktree, which is only waited for here and for a limited time, then
    // the place of the repository. Who holds a later one never waits for an
    // earlier one, so none waits for ever.
    let _alone = Alone::with(main, task.as_str());
    // Before anything is removed: a git that still makes the worktree would
    // write on in what is made anew.
    if !hold::is_free(path, HELD_WAIT)? {
        if hold::is_own(path) {
            return Err(WorktreeError::Resetting {
                task: task.to_string(),
            });
        }
        return Err(WorktreeError::Held {
            path: path.to_path_buf(),
        });
    }
    if let Some(commit) = recorded(main, task, STARTED)? {
        remove_unfinished(main, path, task, &commit)?;
        if fs::symlink_metadata(path).is_ok() {
            return Err(WorktreeError::Unfinished {
                path: path.to_path_buf(),
                detail: format!(
                    "it is not locked with the reason \"{}\", so it may hold other work; save that, run git worktree remove --force on it or remove the folder, then try again",
                    lock_reason(task)
                ),
            });
        }
        forget_start(main, task)?;
    }
    // The branch comes from the main checkout or its configuration, never
    // from the worktree's HEAD, which a Run can rewrite.
    let exists = path.exists();
    let recorded = if exists {
        recorded(main, task, BRANCH)?
    } else {
        None
    };
    let known = recorded.is_some();
    let branch = match recorded {
        Some(branch) => branch,
        None => {
            let head = answer(main, &HEAD_BRANCH)?;
            let Some(base) = head.as_deref().and_then(|head| head.strip_prefix(HEADS)) else {
                return Err(WorktreeError::Detached {
                    main: main.to_path_buf(),
                });
            };
            task_branch(base, task)
        }
    };
    let git_dir = if exists {
        // Before anything is written there, and before any git runs in the
        // worktree, whose files a Run may have written.
        let git_dir = listed_git_dir(main, path)?;
        regular_files(&git_dir)?;
        head_on(&git_dir, &branch)?;
        git_dir
    } else {
        // git fails on a worktree another git has made so far that its
        // `commondir` is there and still empty.
        let adding = Alone::with(main, ADDING);
        set_aside_blockers(main, path)?;
        // Recorded first, so no worktree is ever left without its record; a
        // record without a worktree is written over by the next one.
        record(&adding, main, task, BRANCH, &branch)?;
        let started = start(&adding, main, task, &branch)?;
        add(main, path, task, &branch, &started, limit, adding)?;
        listed_git_dir(main, path)?
    };
    // The jail binds every pointer file read-only, so each must exist; git
    // reads an empty per-worktree configuration as none.
    // One that exists is not opened, as it may be anything by now;
    // `verify_pointers` looks at it.
    let config = git_dir.join(CONFIG_WORKTREE);
    if let Err(error) = fs::File::create_new(&config)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(WorktreeError::Write {
            file: config,
            detail: error.to_string(),
        });
    }
    let tree = TaskWorktree {
        path: path.to_path_buf(),
        branch,
        git_dir,
    };
    verify_pointers(&tree, main)?;
    if !exists {
        // Before the lock goes: a worktree with the record and no lock is
        // refused, and one with the lock alone is whole.
        forget_start(main, task)?;
    } else if !known {
        record(&Alone::with(main, ADDING), main, task, BRANCH, &tree.branch)?;
    }
    let lock = tree.git_dir.join(LOCKED);
    if is_locked(&tree.git_dir, task) {
        fs::remove_file(&lock).map_err(|error| WorktreeError::Unfinished {
            path: lock,
            detail: error.to_string(),
        })?;
    }
    Ok(tree)
}

/// Adds the worktree `path` of `task` on the new branch `branch` in the turn
/// `adding`, then checks out its files, each call for at most `limit`. The
/// branch and the files are those of `commit`, which [`start`] returned:
/// the main checkout may get a commit meanwhile, and the files of another
/// one than the branch is at would undo it in the Task's commit.
///
/// # Errors
///
/// Returns [`WorktreeError::Git`] when a call fails or does not end,
/// [`WorktreeError::NotAtStart`] when the worktree is not at `commit` after
/// all, and [`WorktreeError::NoCommit`] when the base is gone by then. What it
/// made is removed as [`clear_failed`] says.
fn add(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    branch: &str,
    commit: &str,
    limit: Duration,
    adding: Alone,
) -> Result<(), WorktreeError> {
    // git creates the missing parent folders of the new worktree. Its files
    // come after, as they may take long and the next worktree of the
    // repository need not wait for them.
    let reason = lock_reason(task);
    let add: [&std::ffi::OsStr; 10] = [
        "worktree".as_ref(),
        "add".as_ref(),
        "--no-checkout".as_ref(),
        "--lock".as_ref(),
        "--reason".as_ref(),
        reason.as_ref(),
        "-b".as_ref(),
        branch.as_ref(),
        path.as_os_str(),
        commit.as_ref(),
    ];
    let made = closed::making(path, main, &add, limit);
    drop(adding);
    made.map_err(WorktreeError::from)
        .and_then(|_| no_config(main, path))
        // Closed too, as a filter or a hook may be a script of the branch,
        // which earlier Runs wrote.
        .and_then(|()| {
            closed::checked(path, &["read-tree", "--reset", "-u", commit], limit)
                .map_err(WorktreeError::from)
        })
        .and_then(|_| at_start(path, commit, limit))
        // Recovery goes back to the base, so one deleted since its commit was
        // read is refused like one that was never there.
        .and_then(|()| base_commit(main, task, branch, limit))
        .map(drop)
        .map_err(|failed| clear_failed(main, path, task, commit, failed))
}

/// Empties the per-worktree configuration of the new worktree `path` of
/// `main`, before any git runs in it. git copies that of the main checkout,
/// where `git sparse-checkout set` keeps its settings.
///
/// # Errors
///
/// As [`listed_git_dir`], and [`WorktreeError::Write`] when the file cannot be
/// written.
fn no_config(main: &Path, path: &Path) -> Result<(), WorktreeError> {
    let file = listed_git_dir(main, path)?.join(CONFIG_WORKTREE);
    fs::write(&file, "").map_err(|error| WorktreeError::Write {
        file,
        detail: error.to_string(),
    })
}

/// Checks that the new worktree `path` has `commit` checked out and that git
/// can read it, whatever status `git worktree add` gave.
///
/// # Errors
///
/// Returns [`WorktreeError::NotAtStart`] when it does not and
/// [`WorktreeError::Git`] when git cannot be started or does not end.
fn at_start(path: &Path, commit: &str, limit: Duration) -> Result<(), WorktreeError> {
    let args = ["rev-parse", "--verify", "HEAD^{commit}"];
    let head = run::decoded(&closed::closed(path, &args, limit)?);
    let found = match (head.status, head.stdout.trim()) {
        (Some(0), at) if at == commit => return Ok(()),
        (Some(0), at) => format!("it is at {at}"),
        _ => format!("git reads no commit there: {}", head.stderr),
    };
    Err(WorktreeError::NotAtStart {
        path: path.to_path_buf(),
        commit: commit.to_owned(),
        found,
    })
}

/// Returns the commit the [`base`] of the branch `branch` of `task` is at.
///
/// # Errors
///
/// Returns [`WorktreeError::NoCommit`] when it has none or is gone, and
/// [`WorktreeError::Git`] when git cannot read it.
fn base_commit(
    main: &Path,
    task: &TaskKey,
    branch: &str,
    limit: Duration,
) -> Result<String, WorktreeError> {
    let base = base(branch, task);
    repo::branch_commit(main, &base, limit)?.ok_or_else(|| WorktreeError::NoCommit {
        base: base.strip_prefix(HEADS).unwrap_or(&base).to_owned(),
    })
}

/// Removes what an [`add`] that failed with `failed` left of the new
/// worktree `path` of `task`, whose branch started at `commit`. It stays
/// while a process of that call may still write there, for the next
/// [`ensure`] to remove once none does. The next one also takes the record
/// back.
///
/// Returns `failed`, in a [`WorktreeError::NotCleared`] when the removal
/// failed too.
fn clear_failed(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    commit: &str,
    failed: WorktreeError,
) -> WorktreeError {
    if matches!(
        failed,
        WorktreeError::Git(GitError::TimedOut { gone: false, .. })
    ) {
        return failed;
    }
    match remove_unfinished(main, path, task, commit) {
        Ok(()) => failed,
        Err(left) => WorktreeError::NotCleared {
            path: path.to_path_buf(),
            failed: Box::new(failed),
            left: Box::new(left),
        },
    }
}

/// Whether `git_dir`, the git directory of a worktree, is locked for
/// [`lock_reason`] of `task`.
fn is_locked(git_dir: &Path, task: &TaskKey) -> bool {
    let reason = lock_reason(task);
    matches!(pointer(&git_dir.join(LOCKED), &reason), Ok(found) if found == reason)
}

/// The reason git locks the worktree of `task` for until [`ensure`] has made
/// it to its end: what tells one it left half made from any other.
fn lock_reason(task: &TaskKey) -> String {
    format!(
        "eawf is making the worktree of {}",
        task.as_str().to_lowercase()
    )
}

/// Returns the name of the configuration value `field` recorded for the
/// worktree of `task`.
fn record_name(task: &TaskKey, field: &str) -> String {
    format!("{RECORD}.{}.{field}", task.as_str().to_lowercase())
}

/// Returns the value `field` recorded for the worktree of `task` in the
/// repository of `main`; `None` when none is.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started or cannot read the
/// configuration.
fn recorded(main: &Path, task: &TaskKey, field: &str) -> Result<Option<String>, GitError> {
    let name = record_name(task, field);
    let value = answer(main, &["config", "--local", "--get", &name])?;
    Ok(value.filter(|value| !value.is_empty()))
}

/// Returns what the git call `args` prints in the repository of `main`,
/// trimmed; `None` when it exits 1, as `git config`, `rev-parse --verify` and
/// `symbolic-ref` do, the last two with `--quiet`, for what does not exist.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started or exits with any other
/// status, as when it cannot read the configuration: it then says nothing of
/// what it was asked for.
fn answer(main: &Path, args: &[&str]) -> Result<Option<String>, GitError> {
    let output = run::output(main, args)?;
    match output.status {
        Some(0) => Ok(Some(output.stdout.trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(run::failed(args, &output)),
    }
}

/// Records `value` as the value `field` of the worktree of `task`, in place
/// of an earlier one, in the turn `_adding` of [`ADDING`].
///
/// # Errors
///
/// Returns [`GitError`] when git cannot be started or cannot write the
/// configuration, as when another program holds its lock for too long.
fn record(
    _adding: &Alone,
    main: &Path,
    task: &TaskKey,
    field: &str,
    value: &str,
) -> Result<(), GitError> {
    let name = record_name(task, field);
    run::checked(main, &["config", "--local", "--replace-all", &name, value]).map(drop)
}

/// Records in the turn `adding` that `git worktree add` is about to make the
/// worktree of `task` on the new branch `branch`: until [`forget_start`] no
/// worktree of `task` is taken for a whole one, whatever ends the call or the
/// hub.
///
/// Returns the commit the branch starts at, that of its [`base`] whatever
/// `main` has checked out by now.
///
/// # Errors
///
/// With nothing recorded: [`WorktreeError::BranchExists`] when the branch does,
/// [`WorktreeError::NoCommit`] when its base has no commit, and
/// [`WorktreeError::Git`] when git cannot read either or as [`record`].
fn start(
    adding: &Alone,
    main: &Path,
    task: &TaskKey,
    branch: &str,
) -> Result<String, WorktreeError> {
    let reference = format!("{HEADS}{branch}");
    if repo::branch_commit(main, &reference, run::CALL_LIMIT)?.is_some() {
        return Err(WorktreeError::BranchExists {
            branch: branch.to_owned(),
        });
    }
    let commit = base_commit(main, task, branch, run::CALL_LIMIT)?;
    record(adding, main, task, STARTED, &commit)?;
    Ok(commit)
}

/// Takes back what [`start`] recorded for `task`, in a turn of [`ADDING`] of
/// its own, which the caller must not hold.
///
/// # Errors
///
/// As [`record`].
fn forget_start(main: &Path, task: &TaskKey) -> Result<(), GitError> {
    let name = record_name(task, STARTED);
    let _adding = Alone::with(main, ADDING);
    run::checked(main, &["config", "--local", "--unset-all", &name]).map(drop)
}

/// Removes what an unfinished `git worktree add` left of the worktree of
/// `task` at `path`: its git directory, known by its [`lock_reason`] and
/// [`is_of`], the folder that names that directory, and its branch with its
/// lock file. No Run ever worked in it. Anything else at `path` is somebody
/// else's and stays, as does the branch where a worktree has it checked out
/// or when it is no longer at `commit`, where [`start`] saw it begin; the
/// next `git worktree add` names what is in its way. The record [`start`]
/// made stays.
///
/// # Errors
///
/// Returns [`WorktreeError::Unfinished`] when a folder cannot be removed
/// and [`WorktreeError::Git`] when git cannot be started, cannot say where
/// the branch is or cannot delete it, as while a lock file is left, which its
/// message names.
fn remove_unfinished(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    commit: &str,
) -> Result<(), WorktreeError> {
    // A call that adds the worktree of another Task reads every entry, and
    // one half removed would fail it as one half made does.
    let _adding = Alone::with(main, ADDING);
    for entry in linked_entries(main) {
        // The Run of another Task may have written the lock and the `gitdir`
        // of its own entry, whose name it cannot change.
        if !is_locked(&entry, task) || !is_of(&entry, path) || !is_named_for(&entry, path) {
            continue;
        }
        let named = own_git_dir(main, path).ok().flatten();
        if named.is_some() && named == fs::canonicalize(&entry).ok() {
            remove_but_last(path, ".git")?;
        }
        remove_but_last(&entry, LOCKED)?;
    }
    // git makes the folder before it writes anything in it. One that is not
    // empty stays.
    let _ = fs::remove_dir(path);
    if let Some(branch) = recorded(main, task, BRANCH)?
        && !checked_out(main, &branch)
    {
        let reference = format!("{HEADS}{branch}");
        // Only the call that was killed writes this branch.
        let _ = fs::remove_file(main.join(".git").join(format!("{reference}.lock")));
        let at = answer(main, &["rev-parse", "--verify", "--quiet", &reference])?;
        if at.as_deref() == Some(commit) {
            run::checked(main, &["update-ref", "-d", &reference, commit])?;
        }
    }
    Ok(())
}

/// Whether `entry`, the git directory of a worktree, is that of the worktree
/// at `path`, or git was stopped before it wrote whose it is, which it does
/// right after the lock.
fn is_of(entry: &Path, path: &Path) -> bool {
    if is_missing(&entry.join(GITDIR)) {
        return fs::read_dir(entry).is_ok_and(|files| files.count() == 1);
    }
    lists(entry, path)
}

/// Whether `entry`, the git directory of a worktree, names the worktree at
/// `path` as its own.
fn lists(entry: &Path, path: &Path) -> bool {
    pointer(&entry.join(GITDIR), REGULAR).is_ok_and(|named| {
        entry
            .join(named)
            .parent()
            .is_some_and(|tree| resolved(tree) == resolved(path))
    })
}

/// Whether git gave `entry`, the git directory of a worktree, its name for a
/// worktree at `path`: the name of that folder, with a number after it where
/// the name was taken.
fn is_named_for(entry: &Path, path: &Path) -> bool {
    let name = |path: &Path| path.file_name()?.to_str().map(str::to_owned);
    let (Some(entry), Some(folder)) = (name(entry), name(path)) else {
        return false;
    };
    entry
        .strip_prefix(&folder)
        .is_some_and(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Returns `path` with the links in it resolved as far as it exists.
fn resolved(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolved(parent).join(name),
        _ => path.to_path_buf(),
    })
}

/// Removes `folder`, its entry `last` after all others: as long as anything
/// of it is left, `last` still says whose it is.
///
/// # Errors
///
/// Returns [`WorktreeError::Unfinished`] naming `folder` when something in
/// it cannot be removed.
fn remove_but_last(folder: &Path, last: &str) -> Result<(), WorktreeError> {
    let remove = || {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_name() == last {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                // Windows removes a link to a folder as a folder.
                fs::remove_file(entry.path()).or_else(|_| fs::remove_dir(entry.path()))?;
            }
        }
        fs::remove_dir_all(folder)
    };
    remove().map_err(|error: io::Error| WorktreeError::Unfinished {
        path: folder.to_path_buf(),
        detail: error.to_string(),
    })
}

/// Whether the main checkout `main` or a linked worktree of it has `branch`
/// checked out. The files are read here and not by git, which would wait on
/// a FIFO in place of one.
fn checked_out(main: &Path, branch: &str) -> bool {
    std::iter::once(main.join(".git"))
        .chain(linked_entries(main))
        .any(|git_dir| {
            pointer(&git_dir.join(HEAD), branch)
                .is_ok_and(|head| head.strip_prefix(BRANCH_REF) == Some(branch))
        })
}

/// Returns the git directory the `.git` file of the worktree at `path`
/// names, links resolved; `None` when `path` has no such file or it names no
/// folder of a linked worktree of `main`, which the later checks refuse.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] when `.git` is neither a regular
/// file nor a folder.
fn own_git_dir(main: &Path, path: &Path) -> Result<Option<PathBuf>, WorktreeError> {
    let dot_git = path.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(found) if found.is_file() => {}
        Ok(found) if !found.is_dir() => {
            return Err(redirected(&dot_git, REGULAR, kind(found.file_type())));
        }
        Ok(_) | Err(_) => return Ok(None),
    }
    let text = pointer(&dot_git, REGULAR).unwrap_or_default();
    let git_dir = text
        .strip_prefix("gitdir: ")
        .and_then(|named| fs::canonicalize(path.join(named.trim_end())).ok());
    let worktrees = fs::canonicalize(linked(main)).ok();
    Ok(git_dir.filter(|git_dir| git_dir.parent() == worktrees.as_deref()))
}

/// Returns the git directory of the worktree at `path`, links resolved, as
/// the list git keeps in the main checkout `main` has it, once the `.git`
/// file of the worktree names the same one. Runs no git and writes nothing.
///
/// The Run of another Task may have its own entry name `path` too, so the
/// `.git` file picks among those that do, those [`is_named_for`] it if any.
///
/// # Errors
///
/// Returns [`WorktreeError::NotAWorktree`] when the list has no worktree at
/// `path`, and [`WorktreeError::Redirected`] naming the `.git` file when it
/// names anything else, or the `gitdir` of the entry it names when that file
/// does not name the worktree back.
fn listed_git_dir(main: &Path, path: &Path) -> Result<PathBuf, WorktreeError> {
    let dot_git = path.join(".git");
    let named = own_git_dir(main, path)?;
    let mut listed: Vec<PathBuf> = linked_entries(main)
        .filter(|entry| lists(entry, path))
        .map(|entry| resolved(&entry))
        .collect();
    if listed.iter().any(|entry| is_named_for(entry, path)) {
        listed.retain(|entry| is_named_for(entry, path));
    }
    let picked = listed.iter().find(|entry| named.as_ref() == Some(entry));
    let Some(entry) = picked.or(listed.first()) else {
        if let Some(named) = named {
            let named = Repo::without_verbatim_prefix(named);
            let gitdir = named.join(GITDIR);
            let back = pointer(&gitdir, REGULAR)?;
            resolves_to(&gitdir, &named, &back, &dot_git)?;
        }
        return Err(WorktreeError::NotAWorktree {
            path: path.to_path_buf(),
        });
    };
    let git_dir = Repo::without_verbatim_prefix(entry.clone());
    names_git_dir(&dot_git, path, &git_dir)?;
    Ok(git_dir)
}

/// The folder of the git directories of the linked worktrees of `main`.
fn linked(main: &Path) -> PathBuf {
    main.join(".git").join("worktrees")
}

/// The files git reads in the root of a worktree itself.
const READ_IN_ROOT: [&str; 3] = [".gitignore", ".gitattributes", ".gitmodules"];

/// Checks that none of [`READ_IN_ROOT`] in the worktree `root` holds up the
/// git that opens it. git opens no link there, and a folder holds up none.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming the first that would.
fn regular_in_root(root: &Path) -> Result<(), WorktreeError> {
    for name in READ_IN_ROOT {
        let file = root.join(name);
        if let Ok(found) = fs::symlink_metadata(&file)
            && may_wait(found.file_type())
        {
            return Err(redirected(&file, REGULAR, kind(found.file_type())));
        }
    }
    Ok(())
}

/// Whether opening a file of the kind `found` may wait, as on a FIFO.
fn may_wait(found: fs::FileType) -> bool {
    !(found.is_file() || found.is_dir() || found.is_symlink())
}

/// Looks for a file that holds up git in the folders below the worktree
/// `root`: a [`READ_IN_ROOT`] name that is a FIFO or the like, which git
/// reads in every folder it goes through. The search stops after `limit`.
///
/// Returns the first found.
#[must_use]
pub fn waiting_file(root: &Path, limit: Duration) -> Option<PathBuf> {
    let deadline = Instant::now() + limit;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop()
        && Instant::now() < deadline
    {
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(found) = entry.file_type() else {
                continue;
            };
            if found.is_dir() {
                folders.push(entry.path());
            } else if may_wait(found) && READ_IN_ROOT.iter().any(|name| entry.file_name() == *name)
            {
                return Some(entry.path());
            }
        }
    }
    None
}

/// The lock files a git of the worker leaves in the git directory of its
/// worktree when it is killed.
const OWN_LOCKS: [&str; 2] = ["index.lock", "HEAD.lock"];

/// Returns the first lock file in the own git directory of `tree`, a folder
/// or a link of that name included; `None` when there is none.
#[must_use]
pub fn own_lock(tree: &TaskWorktree) -> Option<PathBuf> {
    OWN_LOCKS
        .iter()
        .map(|name| tree.git_dir.join(name))
        .find(|lock| fs::symlink_metadata(lock).is_ok())
}

/// Removes the lock files a killed git left in the own git directory of
/// `tree`, whose pointer files [`verify_pointers`] checked. Only for a
/// worktree every process of the Run is gone from, as the lock of a live git
/// guards what it writes. What is no regular file stays, and so does any
/// lock of the repository's shared git directory, which another worktree's
/// git may hold. The next git call names a lock that stays.
pub fn clear_own_locks(tree: &TaskWorktree) {
    for name in OWN_LOCKS {
        let lock = tree.git_dir.join(name);
        if fs::symlink_metadata(&lock).is_ok_and(|found| found.is_file()) {
            let _ = fs::remove_file(&lock);
        }
    }
}

/// The git directories of the linked worktrees of `main`.
fn linked_entries(main: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(linked(main))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

/// Checks that every file in `folder`, the git directory of a worktree a
/// Run can write or a folder in it, is a regular one, following no link: a
/// FIFO in place of one holds up the git that opens it. Left out are what
/// git never opens to read: a socket, as its own file system monitor makes
/// one, and the hooks of a submodule.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming the first that is not.
fn regular_files(folder: &Path) -> Result<(), WorktreeError> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        // The caller misses a pointer file in a folder that is gone.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(redirected(folder, "a folder to list", &error.to_string()));
        }
    };
    for entry in entries.flatten() {
        let Ok(found) = entry.file_type() else {
            continue;
        };
        if found.is_dir() {
            // Only a git directory has a HEAD beside its hooks; a branch
            // may have the same name.
            if entry.file_name() != HOOKS || fs::symlink_metadata(folder.join(HEAD)).is_err() {
                regular_files(&entry.path())?;
            }
        } else if !found.is_file() && !is_socket(found) {
            return Err(redirected(&entry.path(), REGULAR, kind(found)));
        }
    }
    Ok(())
}

/// Whether `found` is a socket.
#[cfg(unix)]
fn is_socket(found: fs::FileType) -> bool {
    std::os::unix::fs::FileTypeExt::is_socket(&found)
}

/// Windows shows no socket as one.
#[cfg(not(unix))]
const fn is_socket(_found: fs::FileType) -> bool {
    false
}

/// Sets aside what would hold up `git worktree add` in the git directories
/// of the other Task worktrees beside `path`, as git reads the HEAD with the
/// reference it names and the state of a rebase and a bisection of each
/// worktree: one Run could stop the worktrees of all Tasks. The file stays
/// beside its place as `<name>.quarantined`, and the next Run of its own Task
/// is refused for it. A worktree eawf did not make is left alone.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming a file that cannot be set
/// aside, as a pointer file cannot, and [`WorktreeError::Git`] when git
/// cannot be started.
fn set_aside_blockers(main: &Path, path: &Path) -> Result<(), WorktreeError> {
    let made = recorded_tasks(main)?;
    // Without the folder there is no Task worktree yet.
    let Some(trees) = path.parent().and_then(|trees| fs::canonicalize(trees).ok()) else {
        return Ok(());
    };
    for git_dir in linked_entries(main) {
        let is_made = |name: Option<&std::ffi::OsStr>| {
            name.and_then(|name| name.to_str())
                .is_some_and(|name| made.contains(name))
        };
        let gitdir = git_dir.join(GITDIR);
        match pointer(&gitdir, REGULAR) {
            Ok(named) => {
                let named = git_dir.join(named);
                let tree = named.parent();
                let folder = tree
                    .and_then(Path::parent)
                    .and_then(|folder| fs::canonicalize(folder).ok());
                if folder.as_ref() != Some(&trees) || !is_made(tree.and_then(Path::file_name)) {
                    continue;
                }
            }
            // git makes the folder before the file.
            Err(_) if is_missing(&gitdir) => continue,
            Err(refused) if is_made(git_dir.file_name()) => return Err(refused),
            Err(_) => continue,
        }
        let commondir = git_dir.join(COMMONDIR);
        if !is_missing(&commondir) {
            pointer(&commondir, REGULAR)?;
        }
        set_aside_in(&git_dir)?;
    }
    Ok(())
}

/// Whether nothing stands at `file`.
fn is_missing(file: &Path) -> bool {
    fs::symlink_metadata(file).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Returns the Tasks a worktree was made for in the repository of `main`,
/// each key in lower case, as its folder is named. No Run can write what
/// this reads.
///
/// # Errors
///
/// As [`answer`].
fn recorded_tasks(main: &Path) -> Result<BTreeSet<String>, GitError> {
    let pattern = format!(r"^{RECORD}\..*\.{BRANCH}$");
    let args = ["config", "--local", "--name-only", "--get-regexp", &pattern];
    let named = answer(main, &args)?.unwrap_or_default();
    Ok(named
        .lines()
        .filter_map(|name| {
            let name = name.strip_prefix(RECORD)?.strip_prefix('.')?;
            Some(name.strip_suffix(BRANCH)?.strip_suffix('.')?.to_owned())
        })
        .collect())
}

/// [`set_aside_blockers`] in `git_dir`, the git directory of one worktree.
/// The Run may swap any folder in it for a link at any time, so every one is
/// opened without following links and its files are renamed relative to it.
#[cfg(unix)]
fn set_aside_in(git_dir: &Path) -> Result<(), WorktreeError> {
    use std::ffi::OsStr;

    use eawf_platform::folder::{Folder, Kind};

    let refused = |file: &Path, error: &io::Error| redirected(file, REGULAR, &error.to_string());
    let (Some(parent), Some(name)) = (git_dir.parent(), git_dir.file_name()) else {
        return Ok(());
    };
    let opened = Folder::open(parent).and_then(|parent| {
        // git opens a file by its name in a folder nobody can list or write.
        parent.open_to_owner(name)?;
        parent.folder(name)
    });
    let folder = opened.map_err(|error| refused(git_dir, &error))?;
    let (head, bisect) = (OsStr::new(HEAD), OsStr::new(BISECT_START));
    // Any other HEAD may lead git to a FIFO, as through a reference that
    // lies in this folder.
    let leads_astray = match folder.read(head, POINTER_MAX) {
        Ok(text) => !names_a_branch_or_commit(&text),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    };
    for (file, aside) in [(head, leads_astray), (bisect, holds_up(&folder, bisect))] {
        if aside {
            set_aside(&folder, file).map_err(|error| refused(&git_dir.join(file), &error))?;
        }
    }
    for name in REBASES {
        let rebase = OsStr::new(name);
        let whole = match folder.folder(rebase) {
            Ok(open) => READ_IN_REBASE
                .iter()
                .map(OsStr::new)
                .any(|file| holds_up(&open, file) && set_aside(&open, file).is_err()),
            // A folder that cannot be looked into, or a link to one.
            Err(_) => matches!(folder.kind_led_to(rebase), Ok(Kind::Folder)),
        };
        if whole {
            // macOS renames no folder its owner cannot write. A link to one
            // is renamed itself.
            let _ = folder.open_to_owner(rebase);
            set_aside(&folder, rebase).map_err(|error| refused(&git_dir.join(name), &error))?;
        }
    }
    Ok(())
}

/// Whether `head`, the text of a HEAD, names a branch, which lies in the
/// shared git directory, or holds an object id. Every other reference may
/// lie in the git directory of the worktree.
#[cfg(unix)]
fn names_a_branch_or_commit(head: &[u8]) -> bool {
    let Ok(head) = std::str::from_utf8(head) else {
        return false;
    };
    let head = head.trim_end_matches(['\n', '\r']);
    match head.strip_prefix(BRANCH_REF) {
        Some(branch) => {
            !branch.contains(|c: char| c.is_whitespace() || c.is_control())
                && branch
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
        }
        None => matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit()),
    }
}

/// Whether git would wait on the file `name` of `folder`, or on what it
/// leads to.
#[cfg(unix)]
fn holds_up(folder: &eawf_platform::folder::Folder, name: &std::ffi::OsStr) -> bool {
    use eawf_platform::folder::Kind;

    // git does not open what is missing or a link to nothing.
    matches!(folder.kind_led_to(name), Ok(Kind::Fifo | Kind::Device))
}

/// Renames `name` in `folder` to `<name>.quarantined`, or to
/// `<name>.<nanoseconds since 1970>.quarantined` where a folder has that
/// name.
///
/// # Errors
///
/// Returns the error of the second rename.
#[cfg(unix)]
fn set_aside(folder: &eawf_platform::folder::Folder, name: &std::ffi::OsStr) -> io::Result<()> {
    let named = |middle: &str| {
        let mut aside = name.to_owned();
        aside.push(middle);
        aside.push(QUARANTINED);
        aside
    };
    folder.rename(name, &named("")).or_else(|_| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        folder.rename(name, &named(&format!(".{now}")))
    })
}

/// [`set_aside_blockers`] in `git_dir`, the git directory of one worktree.
/// Windows renames nothing relative to an open folder, so a link, which may
/// lead to a pipe, is refused where it stands.
#[cfg(not(unix))]
fn set_aside_in(git_dir: &Path) -> Result<(), WorktreeError> {
    let in_rebases = REBASES.iter().flat_map(|rebase| {
        let rebase = git_dir.join(rebase);
        let files = READ_IN_REBASE.map(|file| rebase.join(file));
        std::iter::once(rebase).chain(files)
    });
    for file in [HEAD, BISECT_START]
        .into_iter()
        .map(|file| git_dir.join(file))
        .chain(in_rebases)
    {
        if let Ok(found) = fs::symlink_metadata(&file)
            && !found.is_file()
            && !found.is_dir()
        {
            return Err(redirected(&file, REGULAR, kind(found.file_type())));
        }
    }
    Ok(())
}

/// Names what `found`, which is no regular file, is.
fn kind(found: fs::FileType) -> &'static str {
    #[cfg(unix)]
    if std::os::unix::fs::FileTypeExt::is_fifo(&found) {
        return "a FIFO";
    }
    if found.is_symlink() {
        "a link"
    } else if found.is_dir() {
        "a folder"
    } else {
        "a special file"
    }
}

/// Checks that the pointer files of `tree`, a Task worktree of the main
/// checkout `main`, still point where [`ensure`] found them: its `.git`
/// file names its git directory, whose `commondir` names `<main>/.git`
/// and whose `gitdir` names that `.git` file, each resolved as git
/// resolves it and compared with links resolved; its `config.worktree` is
/// empty; and its `HEAD` names the Task branch. A Run that rewrote one
/// could make git run on the worktree read a configuration it wrote. Every
/// other file in its git directory must be a regular one too, as git waits
/// on a FIFO it opens, and none of [`READ_IN_ROOT`] may be one.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming the first pointer file
/// that does not hold or cannot be read.
pub fn verify_pointers(tree: &TaskWorktree, main: &Path) -> Result<(), WorktreeError> {
    regular_files(&tree.git_dir)?;
    regular_in_root(&tree.path)?;
    let dot_git = tree.path.join(".git");
    names_git_dir(&dot_git, &tree.path, &tree.git_dir)?;
    let commondir = tree.git_dir.join(COMMONDIR);
    points_at(&commondir, &tree.git_dir, &main.join(".git"))?;
    let gitdir = tree.git_dir.join(GITDIR);
    points_at(&gitdir, &tree.git_dir, &dot_git)?;
    let config = tree.git_dir.join(CONFIG_WORKTREE);
    let found = match read::regular_file(&config, POINTER_MAX) {
        Ok(bytes) if bytes.is_empty() => None,
        Ok(bytes) => Some(format!("{} bytes", bytes.len())),
        Err(error) => Some(error.to_string()),
    };
    if let Some(found) = found {
        return Err(redirected(&config, "an empty file", &found));
    }
    head_on(&tree.git_dir, &tree.branch)
}

/// Checks that `dot_git`, the `.git` file of the worktree at `path`, names
/// `git_dir`.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming `dot_git` when it does not or
/// is no regular file.
fn names_git_dir(dot_git: &Path, path: &Path, git_dir: &Path) -> Result<(), WorktreeError> {
    let expected = git_dir.display().to_string();
    let named = pointer(dot_git, &expected)?;
    let named = named
        .strip_prefix("gitdir: ")
        .ok_or_else(|| redirected(dot_git, &expected, &named))?;
    resolves_to(dot_git, path, named, git_dir)
}

/// Checks that the HEAD in `git_dir`, the git directory of a worktree, names
/// the branch `branch`.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming the HEAD when it does not or
/// cannot be read.
fn head_on(git_dir: &Path, branch: &str) -> Result<(), WorktreeError> {
    let head = git_dir.join(HEAD);
    let expected = format!("branch {branch}");
    let named = pointer(&head, &expected)?;
    match named.strip_prefix(BRANCH_REF) {
        Some(found) if found == branch => Ok(()),
        Some(found) => Err(redirected(&head, &expected, &format!("branch {found}"))),
        None => Err(redirected(&head, &expected, &named)),
    }
}

/// Returns the text of the pointer file `file`, which must name `expected`,
/// without its line end, as git reads it.
///
/// # Errors
///
/// Returns [`WorktreeError::Redirected`] naming `file` when it is no regular
/// file, is longer than [`POINTER_MAX`] or cannot be read as text.
fn pointer(file: &Path, expected: &str) -> Result<String, WorktreeError> {
    if let Ok(found) = fs::symlink_metadata(file)
        && !found.is_file()
    {
        return Err(redirected(file, expected, kind(found.file_type())));
    }
    // It may have become a link or a FIFO since, so the open file counts.
    let text = read::regular_file(file, POINTER_MAX)
        .and_then(|bytes| String::from_utf8(bytes).map_err(io::Error::other))
        .map_err(|error| redirected(file, expected, &error.to_string()))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

/// Checks that the path the pointer file `file` holds is `want`, as
/// [`resolves_to`] does.
///
/// # Errors
///
/// As [`resolves_to`], and when `file` cannot be read as text.
fn points_at(file: &Path, base: &Path, want: &Path) -> Result<(), WorktreeError> {
    let named = pointer(file, &want.display().to_string())?;
    resolves_to(file, base, &named, want)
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
        (Ok(resolved), Ok(wanted)) if resolved == wanted => Ok(()),
        _ => Err(redirected(file, &want.display().to_string(), named)),
    }
}

/// The error of the pointer file `file`, which names `found` and must name
/// `expected`.
fn redirected(file: &Path, expected: &str, found: &str) -> WorktreeError {
    WorktreeError::Redirected {
        file: file.to_path_buf(),
        expected: expected.to_owned(),
        found: found.escape_debug().take(FOUND_CHARS).collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use eawf_model::keys::TaskKey;

    use super::Repo;
    use super::{TaskWorktree, WorktreeError, ensure, task_branch, verify_pointers};
    #[cfg(unix)]
    use super::{ensure_within, linked};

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
        // Git for Windows turns it on for the whole system, and a checkout
        // then writes other bytes than were committed.
        git(dir, &["config", "core.autocrlf", "false"])?;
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
    fn ensure_adds_a_worktree_without_running_a_filter_of_its_branch() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        fs::write(main.join(".gitattributes"), "file filter=mark\n")?;
        git(&main, &["add", ".gitattributes"])?;
        git(&main, &["commit", "--quiet", "-m", "attributes"])?;
        git(&main, &["config", "filter.mark.smudge", "echo ran"])?;

        let tree = ensure(&main, &main.join("tree"), &"ABC-0001".parse()?)?;

        assert_eq!(fs::read_to_string(tree.path.join("file"))?, "one\n");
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

    /// Every git call but `git config` fails on the value until it is unset.
    #[test]
    fn a_failed_look_at_the_checked_out_branch_is_no_detached_head() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        git(&main, &["config", "core.abbrev", "junk"])?;

        let failed = ensure(&main, &main.join("tree"), &"ABC-0001".parse()?);

        assert!(
            matches!(
                &failed,
                Err(WorktreeError::Git(super::GitError::Failed { stderr, .. }))
                    if stderr.contains("core.abbrev")
            ),
            "{failed:?}"
        );
        Ok(())
    }

    /// Each of the two looks fails alone: one at a branch whose commit is
    /// gone, one at a commit whose object is damaged.
    #[test]
    fn a_failed_look_at_a_branch_or_its_base_starts_nothing() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let heads = main.join(".git").join("refs").join("heads");
        let (folder, object) = ("12", "34567890123456789012345678901234567890");
        let adding = super::Alone::with(&main, super::ADDING);

        let made = heads.join("main-abc-0001");
        fs::write(&made, format!("{folder}{object}\n"))?;
        let branch = super::start(&adding, &main, &task, "main-abc-0001");
        fs::remove_file(&made)?;
        let objects = main.join(".git").join("objects").join(folder);
        fs::create_dir_all(&objects)?;
        fs::write(objects.join(object), "junk")?;
        fs::write(heads.join("main"), format!("{folder}{object}\n"))?;
        let base = super::start(&adding, &main, &task, "main-abc-0001");

        for (failed, reason) in [(branch, "missing object"), (base, object)] {
            assert!(
                matches!(&failed, Err(WorktreeError::Git(super::GitError::Failed { stderr, .. }))
                    if stderr.contains(reason)),
                "{reason}: {failed:?}"
            );
        }
        assert_eq!(super::recorded(&main, &task, super::STARTED)?, None);
        Ok(())
    }

    #[test]
    fn a_repository_without_a_commit_gets_no_worktree_and_no_record() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        fs::create_dir_all(&main)?;
        git(&main, &["init", "--quiet", "--initial-branch=main"])?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");

        for _ in 0..2 {
            let failed = ensure(&main, &path, &task);
            assert!(
                matches!(&failed, Err(WorktreeError::NoCommit { base }) if base == "main"),
                "{failed:?}"
            );
            assert_eq!(super::recorded(&main, &task, super::STARTED)?, None);
            nothing_made(&main, &path, "main-abc-0001")?;
        }
        Ok(())
    }

    /// Checks that no folder, git directory or branch is left of the
    /// worktree `path` on `branch`.
    fn nothing_made(main: &Path, path: &Path, branch: &str) -> TestResult {
        assert!(!path.exists(), "the folder is left");
        let name = path.file_name().ok_or("no name")?;
        assert!(!super::linked(main).join(name).exists(), "its git is left");
        let reference = format!("refs/heads/{branch}");
        assert!(
            git(main, &["show-ref", "--verify", &reference]).is_err(),
            "the branch is left"
        );
        Ok(())
    }

    /// Returns the file of the object `name` of the repository `main`.
    fn object(main: &Path, name: &str) -> Result<PathBuf, Box<dyn Error>> {
        let id = crate::run::checked(main, &["rev-parse", name])?;
        let (folder, file) = id.trim().split_at(2);
        Ok(main.join(".git").join("objects").join(folder).join(file))
    }

    /// The base is deleted, alone or with its commit, once that was read.
    #[test]
    fn a_base_that_vanishes_before_the_add_leaves_no_worktree() -> TestResult {
        for with_commit in [false, true] {
            let root = tempfile::tempdir()?;
            let main = plain_root(&root)?.join("main");
            repository(&main, "main")?;
            git(&main, &["checkout", "--quiet", "-b", "feature"])?;
            git(&main, &["commit", "--quiet", "--allow-empty", "-m", "two"])?;
            let commit = object(&main, "feature")?;
            git(&main, &["checkout", "--quiet", "main"])?;
            let trees = main.join("trees");
            let other = ensure(&main, &trees.join("abc-0002"), &"ABC-0002".parse()?)?;
            fs::write(other.path.join("file"), "uncommitted\n")?;
            let (task, path) = ("ABC-0001".parse()?, trees.join("abc-0001"));
            let branch = "feature-abc-0001";
            let adding = super::Alone::with(&main, super::ADDING);
            super::record(&adding, &main, &task, super::BRANCH, branch)?;
            let started = super::start(&adding, &main, &task, branch)?;

            git(&main, &["branch", "--quiet", "-D", "feature"])?;
            if with_commit {
                // Windows removes no file that is read-only.
                fs::rename(&commit, root.path().join("lost"))?;
            }
            let limit = Duration::from_secs(20);
            let added = super::add(&main, &path, &task, branch, &started, limit, adding);

            if with_commit {
                assert!(matches!(&added, Err(WorktreeError::Git(_))), "{added:?}");
            } else {
                assert!(
                    matches!(&added, Err(WorktreeError::NoCommit { base }) if base == "feature"),
                    "{added:?}"
                );
            }
            nothing_made(&main, &path, branch)?;
            assert_eq!(
                fs::read_to_string(other.path.join("file"))?,
                "uncommitted\n"
            );
            assert_eq!(ensure(&main, &other.path, &"ABC-0002".parse()?)?, other);
        }
        Ok(())
    }

    /// git adds a worktree without files whatever its commit holds.
    #[test]
    fn a_start_commit_with_no_tree_to_read_leaves_no_worktree() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        let tree = object(&main, "main^{tree}")?;
        let lost = root.path().join("lost");
        fs::rename(&tree, &lost)?;

        let refused = ensure(&main, &path, &task);

        assert!(
            matches!(&refused, Err(WorktreeError::Git(super::GitError::Failed { command, .. }))
                if command.starts_with("read-tree")),
            "{refused:?}"
        );
        nothing_made(&main, &path, "main-abc-0001")?;
        fs::rename(&lost, &tree)?;
        ensure(&main, &path, &task)?;
        assert!(path.join("file").is_file());
        Ok(())
    }

    #[test]
    fn a_worktree_that_cannot_be_removed_again_names_both_failures() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        let tree = object(&main, "main^{tree}")?;
        let lost = root.path().join("lost");
        fs::rename(&tree, &lost)?;
        let lock = main.join(".git").join("packed-refs.lock");
        fs::write(&lock, "")?;

        let refused = ensure(&main, &path, &task).unwrap_err();

        assert!(
            matches!(&refused, WorktreeError::NotCleared { path: named, .. } if *named == path),
            "{refused:?}"
        );
        let text = refused.to_string();
        for fault in ["read-tree", "packed-refs.lock"] {
            assert!(text.contains(fault), "{fault}: {text}");
        }
        fs::remove_file(&lock)?;
        fs::rename(&lost, &tree)?;
        ensure(&main, &path, &task)?;
        assert!(path.join("file").is_file(), "the next call removes it");
        Ok(())
    }

    #[test]
    fn a_new_worktree_must_be_at_its_start_commit() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let limit = Duration::from_secs(20);
        let started = crate::run::checked(&main, &["rev-parse", "main"])?;
        super::at_start(&tree.path, started.trim(), limit)?;

        let commit = ["commit", "--quiet", "--allow-empty", "-m", "two"];
        git(&tree.path, &commit)?;
        let moved = crate::run::checked(&tree.path, &["rev-parse", "HEAD"])?;
        git(&main, &["branch", "--quiet", "keep", &tree.branch])?;
        let ahead = super::at_start(&tree.path, started.trim(), limit);
        git(&tree.path, &["symbolic-ref", "HEAD", "refs/heads/unborn"])?;
        let unborn = super::at_start(&tree.path, started.trim(), limit);

        for (refused, reason) in [(ahead, moved.trim()), (unborn, "no commit")] {
            assert!(
                matches!(&refused, Err(WorktreeError::NotAtStart { found, .. })
                    if found.contains(reason)),
                "{reason}: {refused:?}"
            );
        }
        Ok(())
    }

    /// Names the main checkout to the copy of a test that runs with a stub
    /// git on its `PATH`.
    #[cfg(unix)]
    const LOSING_GIT_MAIN: &str = "EAWF_TEST_LOSING_GIT_MAIN";

    /// Runs again in a process whose git succeeds at `worktree add` and
    /// loses the new branch at once.
    #[cfg(unix)]
    #[test]
    fn a_worktree_added_without_its_commit_is_removed() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        if let Some(main) = std::env::var_os(LOSING_GIT_MAIN) {
            let main = PathBuf::from(main);
            let path = main.join("trees").join("abc-0001");
            let refused = ensure(&main, &path, &"ABC-0001".parse()?);
            assert!(
                matches!(&refused, Err(WorktreeError::NotAtStart { .. })),
                "{refused:?}"
            );
            return nothing_made(&main, &path, "main-abc-0001");
        }
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let path = std::env::var_os("PATH").ok_or("no PATH")?;
        let real = std::env::split_paths(&path)
            .map(|folder| folder.join("git"))
            .find(|git| git.is_file())
            .ok_or("no git on PATH")?;
        let stub = root.path().join("git");
        let script = format!(
            "#!/bin/sh\n'{}' \"$@\" || exit\ncase \"$*\" in *'worktree add'*)\n  rm '{}' ;;\nesac\n",
            real.display(),
            main.join(".git/refs/heads/main-abc-0001").display()
        );
        fs::write(&stub, script)?;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
        let folders =
            std::iter::once(root.path().to_path_buf()).chain(std::env::split_paths(&path));
        let output = Command::new(std::env::current_exe()?)
            .args([
                "worktree::tests::a_worktree_added_without_its_commit_is_removed",
                "--exact",
                "--nocapture",
            ])
            .env("PATH", std::env::join_paths(folders)?)
            .env(LOSING_GIT_MAIN, &main)
            .stdin(Stdio::null())
            .output()?;
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// The record is what lets a later call remove the branch, in whose way
    /// every `git worktree add` of the Task would be.
    #[test]
    fn a_failed_look_at_a_half_made_branch_keeps_the_record_of_its_start() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        half_made(&main, &tree)?;
        let task: TaskKey = "ABC-0001".parse()?;
        let started = super::recorded(&main, &task, super::STARTED)?;
        assert!(started.is_some());
        git(&main, &["config", "core.abbrev", "junk"])?;

        let failed = ensure(&main, &tree.path, &task);

        assert_eq!(super::recorded(&main, &task, super::STARTED)?, started);
        assert!(
            matches!(&failed, Err(WorktreeError::Git(super::GitError::Failed { command, .. }))
                if command.starts_with("rev-parse")),
            "{failed:?}"
        );
        git(&main, &["config", "--unset", "core.abbrev"])?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
        assert!(tree.path.join("file").is_file(), "the tree is whole");
        Ok(())
    }

    #[test]
    fn task_branch_is_recorded_when_the_worktree_is_made() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc-v0.1")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        let made = ensure(&main, &path, &task)?;

        git(&main, &["checkout", "--quiet", "--detach"])?;
        assert_eq!(ensure(&main, &path, &task)?, made, "detached");
        git(&main, &["checkout", "--quiet", "-b", "feature/abc-v0.2"])?;
        assert_eq!(ensure(&main, &path, &task)?, made, "switched");

        let second = ensure(
            &main,
            &main.join("trees").join("abc-0002"),
            &"ABC-0002".parse()?,
        )?;
        assert_eq!(second.branch, "feature/abc-v0.2-abc-0002");
        Ok(())
    }

    #[test]
    fn task_branch_is_recorded_for_a_worktree_an_earlier_version_made() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        git(
            &main,
            &["config", "--unset", "eawf-worktree.abc-0001.branch"],
        )?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);

        git(&main, &["checkout", "--quiet", "--detach"])?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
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
            matches!(&verdict, Err(WorktreeError::Redirected { file: named, .. }) if named == file),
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
            matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == head),
            "{again:?}"
        );
        Ok(())
    }

    /// Copies the git directory of `tree` to `copy`, as a Run could make one
    /// that git takes for the worktree's own.
    fn copy_entry(tree: &TaskWorktree, main: &Path, copy: &Path) -> TestResult {
        fs::create_dir_all(copy)?;
        for name in ["HEAD", "index"] {
            fs::copy(tree.git_dir.join(name), copy.join(name))?;
        }
        // No Run can write the one of an entry in the list.
        if !copy.join("gitdir").exists() {
            fs::copy(tree.git_dir.join("gitdir"), copy.join("gitdir"))?;
        }
        let common = main.join(".git");
        fs::write(copy.join("commondir"), format!("{}\n", common.display()))?;
        Ok(())
    }

    #[test]
    fn ensure_refuses_a_dot_git_file_that_names_another_entry_and_writes_nothing() -> TestResult {
        for in_the_list in [true, false] {
            let (root, main, tree, other) = trees()?;
            let entry = if in_the_list {
                copy_entry(&tree, &main, &other.git_dir)?;
                other.git_dir
            } else {
                let entry = plain_root(&root)?.join("entry");
                copy_entry(&tree, &main, &entry)?;
                entry
            };
            let own = tree.git_dir.join("config.worktree");
            let named = entry.join("config.worktree");
            for config in [&own, &named] {
                let _ = fs::remove_file(config);
            }
            let dot_git = tree.path.join(".git");
            fs::write(&dot_git, format!("gitdir: {}\n", entry.display()))?;

            let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);

            assert!(
                matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == dot_git),
                "{in_the_list}: {again:?}"
            );
            assert!(!named.exists() && !own.exists(), "{in_the_list}");
        }
        Ok(())
    }

    /// git would wait for ever on the FIFO, and then fail otherwise.
    #[cfg(unix)]
    #[test]
    fn ensure_refuses_a_dot_git_file_that_names_another_entry_before_git_runs() -> TestResult {
        let (root, main, tree, _other) = trees()?;
        let entry = plain_root(&root)?.join("entry");
        copy_entry(&tree, &main, &entry)?;
        fifo(&entry.join("commondir"))?;
        let dot_git = tree.path.join(".git");
        fs::write(&dot_git, format!("gitdir: {}\n", entry.display()))?;

        let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        assert!(
            matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == dot_git),
            "{again:?}"
        );
        Ok(())
    }

    #[test]
    fn ensure_refuses_a_worktree_whose_dot_git_is_a_folder_or_gone() -> TestResult {
        for a_folder in [true, false] {
            let (_root, main, tree, _other) = trees()?;
            let dot_git = tree.path.join(".git");
            fs::remove_file(&dot_git)?;
            if a_folder {
                git(&tree.path, &["init", "--quiet"])?;
            }

            let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);

            assert!(
                matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == dot_git),
                "{a_folder}: {again:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn ensure_refuses_an_entry_whose_gitdir_names_another_worktree() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        let gitdir = tree.git_dir.join("gitdir");
        fs::write(&gitdir, format!("{}\n", other.path.join(".git").display()))?;

        let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        assert!(
            matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == gitdir),
            "{again:?}"
        );
        Ok(())
    }

    /// Has the git directory of `from` name the worktree `to` as its own.
    fn claims(from: &TaskWorktree, to: &TaskWorktree) -> TestResult {
        let named = to.path.join(".git");
        fs::write(
            from.git_dir.join("gitdir"),
            format!("{}\n", named.display()),
        )?;
        Ok(())
    }

    /// Each of the two entries claims the other's worktree once, so in one of
    /// the cases git's list names the claiming one first.
    #[test]
    fn an_entry_of_another_task_that_claims_a_worktree_does_not_block_it() -> TestResult {
        for swapped in [false, true] {
            let (_root, main, one, two) = trees()?;
            let (one, two) = ((one, "ABC-0001"), (two, "ABC-0002"));
            let (kept, claiming) = if swapped { (two, one) } else { (one, two) };
            claims(&claiming.0, &kept.0)?;

            assert_eq!(ensure(&main, &kept.0.path, &kept.1.parse()?)?, kept.0);

            let gitdir = claiming.0.git_dir.join("gitdir");
            let refused = ensure(&main, &claiming.0.path, &claiming.1.parse()?);
            assert!(
                matches!(&refused, Err(WorktreeError::Redirected { file, .. }) if *file == gitdir),
                "{swapped}: {refused:?}"
            );
        }
        Ok(())
    }

    /// Two Runs worked together: a reset would go to the wrong entry.
    #[test]
    fn ensure_refuses_an_entry_of_another_task_both_pointers_name() -> TestResult {
        for swapped in [false, true] {
            let (_root, main, one, two) = trees()?;
            let (one, two) = ((one, "ABC-0001"), (two, "ABC-0002"));
            let (tree, other) = if swapped { (two, one) } else { (one, two) };
            claims(&other.0, &tree.0)?;
            fs::copy(tree.0.git_dir.join("HEAD"), other.0.git_dir.join("HEAD"))?;
            let dot_git = tree.0.path.join(".git");
            fs::write(&dot_git, format!("gitdir: {}\n", other.0.git_dir.display()))?;

            let refused = ensure(&main, &tree.0.path, &tree.1.parse()?);

            let own = tree.0.git_dir.display().to_string();
            assert!(
                matches!(&refused, Err(WorktreeError::Redirected { file, expected, .. })
                    if *file == dot_git && *expected == own),
                "{swapped}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn an_entry_that_claims_a_half_made_worktree_is_not_removed_with_it() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        half_made(&main, &tree)?;
        fs::copy(tree.git_dir.join("locked"), other.git_dir.join("locked"))?;
        claims(&other, &tree)?;
        fs::write(other.path.join("work"), "kept\n")?;

        let ensured = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        // git refuses a worktree at a path another entry names. On Windows
        // it takes the claim, spelled with backslashes, for another path.
        match &ensured {
            Err(WorktreeError::Git(_)) => {
                assert!(!tree.git_dir.exists(), "the half-made entry goes");
            }
            made => assert_eq!(made.as_ref().ok(), Some(&tree), "{ensured:?}"),
        }
        assert!(other.git_dir.join("HEAD").is_file());
        assert!(other.path.join("work").is_file());
        Ok(())
    }

    #[test]
    fn a_record_that_cannot_be_read_is_an_error_and_not_missing() -> TestResult {
        for malformed in [true, false] {
            let (_root, main, tree, _other) = trees()?;
            let task: TaskKey = "ABC-0001".parse()?;
            assert_eq!(super::recorded(&main, &task, super::STARTED)?, None);
            let config = main.join(".git").join("config");
            if malformed {
                fs::write(&config, "[broken")?;
            } else {
                fs::remove_file(&config)?;
                fs::create_dir(&config)?;
            }

            for field in [super::BRANCH, super::STARTED] {
                let read = super::recorded(&main, &task, field);
                assert!(
                    matches!(&read, Err(super::GitError::Failed { .. })),
                    "{malformed}: {read:?}"
                );
            }
            let tasks = super::recorded_tasks(&main);
            assert!(
                matches!(&tasks, Err(super::GitError::Failed { .. })),
                "{malformed}: {tasks:?}"
            );
            let refused = ensure(&main, &tree.path, &task);
            assert!(
                matches!(&refused, Err(WorktreeError::Git(_))),
                "{malformed}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn redirected_names_the_expected_branch() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let head = tree.git_dir.join("HEAD");
        let long = format!("\u{1b}[31m{}", "x".repeat(500));
        let cut = format!("\\u{{1b}}[31m{}", "x".repeat(super::FOUND_CHARS - 10));
        for (text, names) in [
            ("ref: refs/heads/main\n", "branch main"),
            ("0123456789\n", "0123456789"),
            ("", ""),
            (&long, &cut),
        ] {
            fs::write(&head, text)?;
            let refused = verify_pointers(&tree, &main).unwrap_err();
            assert_eq!(
                refused.to_string(),
                format!(
                    "{} does not point where the Task worktree's git does: expected branch main-abc-0001, found {names}",
                    head.display()
                )
            );
            assert_eq!(
                refused,
                WorktreeError::Redirected {
                    file: head.clone(),
                    expected: "branch main-abc-0001".to_owned(),
                    found: names.to_owned(),
                }
            );
        }
        fs::remove_file(&head)?;
        let missing = verify_pointers(&tree, &main);
        assert!(
            matches!(&missing, Err(WorktreeError::Redirected { found, .. }) if !found.is_empty()),
            "{missing:?}"
        );
        Ok(())
    }

    /// Puts a FIFO in place of `file`.
    #[cfg(unix)]
    fn fifo(file: &Path) -> TestResult {
        if fs::symlink_metadata(file).is_ok() {
            fs::remove_file(file)?;
        }
        let made = Command::new("mkfifo")
            .arg(file)
            .stdin(Stdio::null())
            .status()?;
        assert!(made.success(), "{}", file.display());
        Ok(())
    }

    /// Without the check git, or the read of the file, would wait for ever.
    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_a_file_git_opens_is_refused_before_git_runs() -> TestResult {
        for name in [
            "HEAD",
            "index",
            "commondir",
            "gitdir",
            "config.worktree",
            "ORIG_HEAD",
            "logs/HEAD",
        ] {
            let (_root, main, tree, _other) = trees()?;
            let file = tree.git_dir.join(name);
            fifo(&file)?;

            refused(&tree, &main, &file)?;
            let again = ensure(&main, &tree.path, &"ABC-0001".parse()?).unwrap_err();
            assert!(
                matches!(&again, WorktreeError::Redirected { file: named, .. } if *named == file),
                "{name}: {again:?}"
            );
            let text = again.to_string();
            assert!(
                text.ends_with("expected a regular file, found a FIFO"),
                "{text}"
            );
        }
        let (_root, main, tree, _other) = trees()?;
        let dot_git = tree.path.join(".git");
        fifo(&dot_git)?;
        refused(&tree, &main, &dot_git)?;
        let again = ensure(&main, &tree.path, &"ABC-0001".parse()?);
        assert!(
            matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == dot_git),
            "{again:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_head_that_is_a_link_to_a_right_one_is_refused() -> TestResult {
        let (root, main, tree, _other) = trees()?;
        let head = tree.git_dir.join("HEAD");
        let moved = plain_root(&root)?.join("moved");
        fs::rename(&head, &moved)?;
        std::os::unix::fs::symlink(&moved, &head)?;
        refused(&tree, &main, &head)
    }

    /// `git worktree add` reads the HEAD of every worktree, and where one is
    /// detached the branch its rebase started from.
    #[cfg(unix)]
    #[test]
    fn a_fifo_in_another_worktree_is_set_aside_and_refused_for_its_own_task() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        for (name, linked, mode) in [
            ("HEAD", false, 0o755),
            ("HEAD", true, 0o755),
            ("rebase-merge/head-name", false, 0o755),
            ("rebase-merge/head-name", true, 0o755),
            ("rebase-merge/head-name", false, 0o111),
            ("rebase-merge/onto", false, 0o500),
            ("rebase-apply/onto", false, 0o755),
            ("BISECT_START", false, 0o755),
            ("HEAD", false, 0o111),
        ] {
            let (root, main, tree, _other) = trees()?;
            if name != "HEAD" {
                git(&tree.path, &["checkout", "--quiet", "--detach"])?;
            }
            let file = tree.git_dir.join(name);
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            if linked {
                let target = plain_root(&root)?.join("fifo");
                fifo(&target)?;
                let _ = fs::remove_file(&file);
                std::os::unix::fs::symlink(&target, &file)?;
            } else {
                fifo(&file)?;
            }

            let folder = file.parent().ok_or("no parent")?;
            fs::set_permissions(folder, fs::Permissions::from_mode(mode))?;
            if mode == 0o111 {
                refused(&tree, &main, folder)?;
            }

            let path = main.join("trees").join("abc-0003");
            let limit = Duration::from_secs(5);
            let added = ensure_within(&main, &path, &"ABC-0003".parse()?, limit)?;

            assert!(path.join("file").is_file());
            assert_eq!(added.branch, "main-abc-0003");
            let whole = name.starts_with("rebase") && mode != 0o755;
            let named = if whole { "rebase-merge" } else { name };
            let aside = tree.git_dir.join(format!("{named}.quarantined"));
            let own = ensure(&main, &tree.path, &"ABC-0001".parse()?);
            assert!(
                matches!(&own, Err(WorktreeError::Redirected { file, .. }) if file.starts_with(&aside)),
                "{name}: {own:?}"
            );
        }
        Ok(())
    }

    /// The hub was killed, and with it only the git it started itself: the
    /// checkout of the new worktree, a child of that git, goes on.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_worktree_a_child_of_a_dead_git_still_writes_is_left_alone() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        fs::create_dir_all(main.join(".git/info"))?;
        let attributes = main.join(".git/info/attributes");
        fifo(&attributes)?;
        // The calls of `ensure`, whose place in this process a hub that is
        // gone does not hold.
        let adding = super::Alone::with(&main, super::ADDING);
        super::record(&adding, &main, &task, super::BRANCH, "main-abc-0001")?;
        super::start(&adding, &main, &task, "main-abc-0001")?;
        drop(adding);
        let earlier = {
            let (main, path) = (main.clone(), path.clone());
            let reason = super::lock_reason(&task);
            std::thread::spawn(move || {
                let folder = path.display().to_string();
                let add = ["worktree", "add", "--lock", "--reason", &reason, "-b"];
                let add = [&add[..], &["main-abc-0001", &folder]].concat();
                crate::closed::making(&path, &main, &add, Duration::from_secs(60)).is_err()
            })
        };
        // The checkout opens the FIFO to read it.
        let writer = fs::OpenOptions::new().write(true).open(&attributes)?;
        let named = path.as_os_str().as_encoded_bytes();
        let adding = fs::read_dir("/proc")?.flatten().find(|process| {
            let line = fs::read(process.path().join("cmdline")).unwrap_or_default();
            let mut args = line.split(|byte| *byte == 0);
            args.any(|arg| arg == named)
        });
        let adding = adding.ok_or("no git adds the worktree")?.file_name();
        let killed = Command::new("kill")
            .arg("-9")
            .arg(&adding)
            .stdin(Stdio::null())
            .status()?;
        assert!(killed.success());

        let refused = ensure(&main, &path, &task);

        assert!(
            matches!(&refused, Err(WorktreeError::Held { path: held }) if *held == path),
            "{refused:?}"
        );
        assert!(
            linked(&main).join("abc-0001").exists(),
            "nothing is removed"
        );
        drop(writer);
        assert!(earlier.join().map_err(|_| "the earlier call panicked")?);
        fs::remove_file(&attributes)?;
        assert_eq!(ensure(&main, &path, &task)?.branch, "main-abc-0001");
        Ok(())
    }

    /// git follows a HEAD to the reference it names, and all of these lie in
    /// the git directory of the worktree, which its Run can write.
    #[cfg(unix)]
    #[test]
    fn a_head_that_leads_to_a_fifo_is_set_aside_and_refused_for_its_own_task() -> TestResult {
        for (head, reference, target) in [
            ("ref: refs/worktree/x\n", "refs/worktree/x", None),
            ("ref: refs/bisect/x\n", "refs/bisect/x", None),
            ("ref: refs/rewritten/x\n", "refs/rewritten/x", None),
            ("ref: MY_HEAD\n", "MY_HEAD", None),
            ("ref:MY_HEAD", "MY_HEAD", None),
            (
                "ref: refs/worktree/x\n",
                "refs/worktree/y",
                Some("refs/worktree/x"),
            ),
            ("ref: refs/heads/../worktree/x\n", "refs/worktree/x", None),
        ] {
            let (_root, main, tree, _other) = trees()?;
            let fifo_at = tree.git_dir.join(reference);
            fs::create_dir_all(fifo_at.parent().ok_or("no parent")?)?;
            fifo(&fifo_at)?;
            if let Some(chained) = target {
                fs::write(tree.git_dir.join(chained), format!("ref: {reference}\n"))?;
            }
            fs::write(tree.git_dir.join("HEAD"), head)?;

            let path = main.join("trees").join("abc-0003");
            let limit = Duration::from_secs(5);
            let added = ensure_within(&main, &path, &"ABC-0003".parse()?, limit)
                .map_err(|error| format!("{head:?}: {error}"))?;

            assert_eq!(added.branch, "main-abc-0003");
            let aside = fs::read_to_string(tree.git_dir.join("HEAD.quarantined"))?;
            assert_eq!(aside, head);
            fs::remove_file(&fifo_at)?;
            let own = ensure(&main, &tree.path, &"ABC-0001".parse()?);
            assert!(
                matches!(&own, Err(WorktreeError::Redirected { file, .. }) if *file == tree.git_dir.join("HEAD")),
                "{head:?}: {own:?}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_head_on_a_branch_or_a_commit_is_not_set_aside() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        git(&tree.path, &["checkout", "--quiet", "--detach"])?;
        git(&other.path, &["checkout", "--quiet", "-b", "feature/a.b"])?;
        let heads = [&tree, &other].map(|tree| tree.git_dir.join("HEAD"));
        let before = heads.each_ref().map(|head| fs::read(head).ok());

        ensure(&main, &main.join("trees/abc-0003"), &"ABC-0003".parse()?)?;

        assert_eq!(heads.each_ref().map(|head| fs::read(head).ok()), before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_set_aside_beside_a_folder_that_has_its_new_name() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        fifo(&tree.git_dir.join("HEAD"))?;
        fs::create_dir_all(tree.git_dir.join("HEAD.quarantined/full"))?;

        let path = main.join("trees").join("abc-0003");
        ensure_within(&main, &path, &"ABC-0003".parse()?, Duration::from_secs(5))?;

        assert!(!tree.git_dir.join("HEAD").exists());
        Ok(())
    }

    /// Whether something reads `fifo` or waits to: only then does an open to
    /// write it return.
    #[cfg(unix)]
    fn has_reader(fifo: &Path) -> bool {
        let (send, opened) = std::sync::mpsc::channel();
        let fifo = fifo.to_path_buf();
        std::thread::spawn(move || {
            let _ = send.send(fs::OpenOptions::new().write(true).open(fifo).is_ok());
        });
        opened.recv_timeout(Duration::from_millis(500)) == Ok(true)
    }

    /// The checkout of the new worktree waits for the attributes.
    #[cfg(unix)]
    #[test]
    fn a_worktree_whose_creation_ran_out_of_time_is_removed_and_made_anew() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        fs::create_dir_all(main.join(".git/info"))?;
        let attributes = main.join(".git/info/attributes");
        fifo(&attributes)?;

        let limited = ensure_within(&main, &path, &task, Duration::from_secs(1));

        assert!(
            matches!(
                &limited,
                Err(WorktreeError::Git(super::GitError::TimedOut { command, .. }))
                    if command.starts_with("read-tree")
            ),
            "{limited:?}"
        );
        assert!(!has_reader(&attributes), "a child of git lives on");
        assert!(!path.exists());
        assert!(!linked(&main).join("abc-0001").exists());
        fs::remove_file(&attributes)?;
        let made = ensure(&main, &path, &task)?;
        assert_eq!(made.branch, "main-abc-0001");
        assert!(path.join("file").is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn verify_pointers_refuses_a_fifo_git_reads_in_the_root_but_no_link() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        for name in super::READ_IN_ROOT {
            let file = tree.path.join(name);
            std::os::unix::fs::symlink("elsewhere", &file)?;
            verify_pointers(&tree, &main)?;
            fs::remove_file(&file)?;
            let made = Command::new("mkfifo")
                .arg(&file)
                .stdin(Stdio::null())
                .status()?;
            assert!(made.success());
            refused(&tree, &main, &file)?;
            fs::remove_file(&file)?;
        }
        Ok(())
    }

    /// Makes the worktree `tree` of `ABC-0001` one a stopped hub left half
    /// made, its branch having started at the main checkout's commit.
    fn half_made(main: &Path, tree: &TaskWorktree) -> TestResult {
        let head = fs::read_to_string(main.join(".git/refs/heads/main"))?;
        let started = "eawf-worktree.abc-0001.started";
        git(main, &["config", started, head.trim()])?;
        fs::write(
            tree.git_dir.join("locked"),
            "eawf is making the worktree of abc-0001\n",
        )?;
        Ok(())
    }

    /// The commit another program makes in the main checkout after the Task's
    /// start was recorded and before git adds the worktree.
    #[test]
    fn a_commit_in_main_while_a_worktree_is_added_leaves_no_older_files() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        let adding = super::Alone::with(&main, super::ADDING);
        let started = super::start(&adding, &main, &task, "main-abc-0001")?;
        fs::write(main.join("file"), "two\n")?;
        git(&main, &["commit", "--quiet", "-a", "-m", "two"])?;

        let limit = Duration::from_secs(20);
        super::add(
            &main,
            &path,
            &task,
            "main-abc-0001",
            &started,
            limit,
            adding,
        )?;

        let branch = fs::read_to_string(main.join(".git/refs/heads/main-abc-0001"))?;
        assert_eq!(branch.trim(), started);
        let recorded = super::recorded(&main, &task, super::STARTED)?;
        assert_eq!(recorded, Some(started));
        assert_eq!(fs::read_to_string(path.join("file"))?, "one\n");
        git(&path, &["diff", "--quiet", "HEAD"])
    }

    /// The operator checks another branch out after the name of the first was
    /// read and before its commit is.
    #[test]
    fn a_branch_switch_in_main_puts_no_commit_of_the_other_on_the_task_branch() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature")?;
        let feature = fs::read_to_string(main.join(".git/refs/heads/feature"))?;
        git(&main, &["checkout", "--quiet", "-b", "other"])?;
        fs::write(main.join("file"), "two\n")?;
        git(&main, &["commit", "--quiet", "-a", "-m", "two"])?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = main.join("trees").join("abc-0001");
        let branch = "feature-abc-0001";
        let limit = Duration::from_secs(20);

        let adding = super::Alone::with(&main, super::ADDING);
        let started = super::start(&adding, &main, &task, branch)?;
        super::add(&main, &path, &task, branch, &started, limit, adding)?;

        assert_eq!(started, feature.trim());
        let made = fs::read_to_string(main.join(".git/refs/heads").join(branch))?;
        assert_eq!(made, feature);
        assert_eq!(fs::read_to_string(path.join("file"))?, "one\n");

        // The first branch may be gone by then.
        let adding = super::Alone::with(&main, super::ADDING);
        let gone = super::start(&adding, &main, &"ABC-0002".parse()?, "gone-abc-0002");
        assert!(
            matches!(&gone, Err(WorktreeError::NoCommit { base }) if base == "gone"),
            "{gone:?}"
        );
        Ok(())
    }

    /// git creates `commondir` first and then writes it.
    #[test]
    fn a_worktree_is_added_once_no_other_is_half_written() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let adding = super::Alone::with(&main, super::ADDING);
        let commondir = tree.git_dir.join("commondir");
        let whole = fs::read(&commondir)?;
        fs::write(&commondir, "")?;
        let next = {
            let main = main.clone();
            let task: TaskKey = "ABC-0003".parse()?;
            std::thread::spawn(move || {
                let path = main.join("trees").join("abc-0003");
                ensure(&main, &path, &task).map_err(|error| error.to_string())
            })
        };
        // One that did not wait would have failed by then.
        std::thread::sleep(Duration::from_millis(500));
        fs::write(&commondir, whole)?;
        drop(adding);

        let made = next.join().map_err(|_| "the call panicked")??;

        assert!(made.path.join("file").is_file());
        assert_eq!(made.branch, "main-abc-0003");
        Ok(())
    }

    /// The call that adds a worktree reads the entries of all others.
    #[test]
    fn a_half_made_worktree_is_removed_while_no_other_is_added() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        half_made(&main, &tree)?;
        let adding = super::Alone::with(&main, super::ADDING);
        let next = {
            let (main, path) = (main.clone(), tree.path.clone());
            let task: TaskKey = "ABC-0001".parse()?;
            std::thread::spawn(move || {
                ensure(&main, &path, &task).map_err(|error| error.to_string())
            })
        };
        // One that did not wait would have removed it by then.
        std::thread::sleep(Duration::from_millis(500));
        let entry = ["gitdir", "commondir", "HEAD"].map(|file| tree.git_dir.join(file).is_file());
        drop(adding);

        let made = next.join().map_err(|_| "the call panicked")??;

        assert_eq!(entry, [true; 3], "it is whole while another is added");
        assert_eq!(made, tree);
        assert!(!tree.git_dir.join("locked").exists());
        Ok(())
    }

    /// A git that adds a worktree starts others, and Windows refuses each of
    /// them the configuration while it is replaced.
    #[test]
    fn the_configuration_is_not_written_while_a_worktree_is_added() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        let branch = "eawf-worktree.abc-0001.branch";
        let config = main.join(".git").join("config");
        git(&main, &["config", "--unset-all", branch])?;
        git(&main, &["config", "eawf-worktree.abc-0002.started", "one"])?;
        let before = fs::read(&config)?;
        let adding = super::Alone::with(&main, super::ADDING);
        let recorded = {
            let (main, path, task) = (main.clone(), tree.path.clone(), task.clone());
            std::thread::spawn(move || ensure(&main, &path, &task).map_err(|e| e.to_string()))
        };
        let forgotten = {
            let main = main.clone();
            let other: TaskKey = "ABC-0002".parse()?;
            std::thread::spawn(move || super::forget_start(&main, &other))
        };
        // Those that did not wait would have written by then.
        std::thread::sleep(Duration::from_millis(500));
        let meanwhile = fs::read(&config)?;
        drop(adding);

        assert_eq!(recorded.join().map_err(|_| "the call panicked")??, tree);
        forgotten.join().map_err(|_| "the call panicked")??;

        assert_eq!(
            String::from_utf8(meanwhile)?,
            String::from_utf8(before)?,
            "nothing is written while a worktree is added"
        );
        assert_eq!(
            super::recorded(&main, &task, super::BRANCH)?,
            Some(tree.branch)
        );
        let other = "ABC-0002".parse()?;
        assert_eq!(super::recorded(&main, &other, super::STARTED)?, None);
        Ok(())
    }

    /// The checkout of a new worktree waits for the attributes while another
    /// Task's branch is recorded.
    #[cfg(unix)]
    #[test]
    fn a_slow_checkout_holds_up_no_other_write_of_the_configuration() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let branch = "eawf-worktree.abc-0001.branch";
        git(&main, &["config", "--unset-all", branch])?;
        fs::create_dir_all(main.join(".git/info"))?;
        let attributes = main.join(".git/info/attributes");
        fifo(&attributes)?;
        let slow = {
            let main = main.clone();
            let task: TaskKey = "ABC-0003".parse()?;
            std::thread::spawn(move || {
                let path = main.join("trees").join("abc-0003");
                ensure_within(&main, &path, &task, Duration::from_secs(20))
            })
        };
        // This open returns once the checkout reads.
        let writer = fs::OpenOptions::new().write(true).open(&attributes)?;
        let (send, done) = std::sync::mpsc::channel();
        {
            let (main, path) = (main.clone(), tree.path.clone());
            let task: TaskKey = "ABC-0001".parse()?;
            std::thread::spawn(move || {
                let _ = send.send(ensure(&main, &path, &task).map_err(|e| e.to_string()));
            });
        }

        let made = done.recv_timeout(Duration::from_secs(10));
        let checked_out = main.join("trees").join("abc-0003").join("file").exists();
        fs::remove_file(&attributes)?;
        drop(writer);

        slow.join().map_err(|_| "the slow call panicked")??;
        assert_eq!(made??, tree);
        assert!(!checked_out, "the checkout went on meanwhile");
        git(&main, &["config", "--get", branch])
    }

    /// Each call looks at what git has written so far of the others.
    #[test]
    fn worktrees_of_several_tasks_are_made_at_the_same_time() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        for round in 0..5 {
            let calls = (1..=7).map(|number| {
                let main = main.clone();
                std::thread::spawn(move || {
                    let name = format!("abc-{round:02}{number:02}");
                    let task: TaskKey = name.to_uppercase().parse().map_err(|_| name.clone())?;
                    let path = main.join("trees").join(&name);
                    ensure(&main, &path, &task).map_err(|error| format!("{name}: {error}"))
                })
            });
            for call in calls.collect::<Vec<_>>() {
                call.join().map_err(|_| "a call panicked")??;
            }
        }
        Ok(())
    }

    #[test]
    fn a_worktree_that_was_left_is_refused_until_it_is_taken_up() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        super::leave(&tree.path, "its reset did not end")?;

        let refused = ensure(&main, &tree.path, &task);

        let error = refused.err().ok_or("not refused")?;
        assert!(matches!(&error, WorktreeError::Left { .. }), "{error:?}");
        let text = error.to_string();
        assert!(text.starts_with("its reset did not end; "), "{text}");
        assert!(text.contains("abc-0001.left"), "{text}");
        assert!(text.ends_with("goes into that Run"), "{text}");
        let file = fs::read_to_string(tree.path.with_file_name("abc-0001.left"))?;
        assert_eq!(file, text, "the operator reads either");
        assert_eq!(super::ensure_left(&main, &tree.path, &task)?, tree);
        super::take_up(&tree.path)?;
        super::take_up(&tree.path)?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);

        // Nothing is left of a worktree the operator removed.
        super::leave(&tree.path, "its reset did not end")?;
        git(
            &main,
            &[
                "worktree",
                "remove",
                "--force",
                &tree.path.to_string_lossy(),
            ],
        )?;
        git(&main, &["branch", "--quiet", "-D", &tree.branch])?;
        ensure(&main, &tree.path, &task)?;
        ensure(&main, &tree.path, &task)?;
        Ok(())
    }

    #[test]
    fn a_half_made_worktree_stays_while_the_git_that_made_it_may_still_run() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        half_made(&main, &tree)?;
        let head = fs::read_to_string(main.join(".git/refs/heads/main"))?;
        let killed = |gone| crate::GitError::TimedOut {
            command: "worktree add".to_owned(),
            seconds: 1,
            gone,
        };

        let clear = |gone| {
            let failed = WorktreeError::Git(killed(gone));
            let error = super::clear_failed(&main, &tree.path, &task, head.trim(), failed.clone());
            assert_eq!(error, failed);
        };
        clear(false);
        assert!(tree.path.join("file").is_file(), "it may still be written");
        assert!(tree.git_dir.join("locked").is_file());

        clear(true);
        assert!(!tree.path.exists());
        assert!(!tree.git_dir.exists());
        Ok(())
    }

    #[test]
    fn a_worktree_a_stopped_hub_left_half_made_is_made_anew() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        let started = "eawf-worktree.abc-0001.started";
        half_made(&main, &tree)?;
        fs::remove_file(tree.path.join("file"))?;
        for lock in ["index.lock", "HEAD.lock"] {
            fs::write(tree.git_dir.join(lock), "")?;
        }
        fs::write(main.join(".git/refs/heads/main-abc-0001.lock"), "")?;

        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
        assert!(tree.path.join("file").is_file(), "the tree is whole");
        for lock in ["index.lock", "locked"] {
            assert!(!tree.git_dir.join(lock).exists(), "{lock}");
        }
        assert!(
            git(&main, &["config", "--get", started]).is_err(),
            "a finished worktree is kept from then on"
        );

        // git stopped before it wrote where its worktree is, which it does
        // next after the lock.
        fs::remove_dir_all(&tree.path)?;
        fs::remove_dir_all(&tree.git_dir)?;
        fs::create_dir(&tree.git_dir)?;
        half_made(&main, &tree)?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
        assert!(tree.path.join("file").is_file(), "the tree is whole");
        Ok(())
    }

    #[test]
    fn a_half_made_worktree_whose_branch_moved_on_keeps_the_branch() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        git(
            &tree.path,
            &["commit", "--quiet", "--allow-empty", "-m", "two"],
        )?;
        half_made(&main, &tree)?;
        let branch = main.join(".git/refs/heads/main-abc-0001");
        let head = fs::read_to_string(&branch)?;

        let refused = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        assert!(
            matches!(&refused, Err(WorktreeError::BranchExists { .. })),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(&branch)?, head);
        Ok(())
    }

    /// The hub was killed before git made anything, and what stands at the
    /// path now is the operator's.
    #[test]
    fn a_stale_start_record_removes_nothing_the_operator_made() -> TestResult {
        for branch in [Some("main-abc-0001"), Some("mine"), None] {
            let root = tempfile::tempdir()?;
            let main = plain_root(&root)?.join("main");
            repository(&main, "main")?;
            let head = fs::read_to_string(main.join(".git/refs/heads/main"))?;
            for (field, value) in [("branch", "main-abc-0001"), ("started", head.trim())] {
                let name = format!("eawf-worktree.abc-0001.{field}");
                git(&main, &["config", &name, value])?;
            }
            let path = main.join("trees").join("abc-0001");
            if let Some(branch) = branch {
                let path = path.to_str().ok_or("no text")?;
                git(&main, &["worktree", "add", "--quiet", "-b", branch, path])?;
            } else {
                fs::create_dir_all(&path)?;
            }
            fs::write(path.join("work"), "kept\n")?;

            let made = ensure(&main, &path, &"ABC-0001".parse()?);

            assert!(made.is_err(), "{branch:?}: {made:?}");
            assert_eq!(ensure(&main, &path, &"ABC-0001".parse()?), made);
            assert!(path.join("work").is_file(), "{branch:?}");
            if let Some(branch) = branch {
                let reference = main.join(".git/refs/heads").join(branch);
                assert!(reference.is_file(), "{branch}");
            }
        }
        Ok(())
    }

    /// Someone unlocked the worktree while it was made, so nothing says how
    /// far it got.
    #[test]
    fn a_half_made_worktree_with_no_lock_is_refused_until_it_is_removed() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        half_made(&main, &tree)?;
        fs::remove_file(tree.path.join("file"))?;
        let path = tree.path.to_str().ok_or("no text")?;
        git(&main, &["worktree", "unlock", path])?;

        for _ in 0..2 {
            let refused = ensure(&main, &tree.path, &task);
            assert!(
                matches!(&refused, Err(WorktreeError::Unfinished { path, detail })
                    if *path == tree.path && detail.contains("git worktree remove")),
                "{refused:?}"
            );
        }

        git(&main, &["worktree", "remove", "--force", path])?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
        assert!(tree.path.join("file").is_file(), "the tree is whole");
        Ok(())
    }

    /// The hub was killed between the end of the record and that of the lock.
    #[test]
    fn a_whole_worktree_left_locked_is_kept_and_unlocked() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        half_made(&main, &tree)?;
        git(
            &main,
            &["config", "--unset", "eawf-worktree.abc-0001.started"],
        )?;
        fs::write(tree.path.join("work"), "kept\n")?;

        assert_eq!(ensure(&main, &tree.path, &"ABC-0001".parse()?)?, tree);

        assert!(tree.path.join("work").is_file());
        assert!(!tree.git_dir.join("locked").exists());
        Ok(())
    }

    /// A Run can write the lock of its own Task's worktree.
    #[test]
    fn the_lock_text_of_one_task_in_the_worktree_of_another_removes_nothing() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        half_made(&main, &tree)?;
        fs::write(
            other.git_dir.join("locked"),
            "eawf is making the worktree of abc-0001\n",
        )?;
        fs::write(other.path.join("work"), "kept\n")?;

        assert_eq!(ensure(&main, &tree.path, &"ABC-0001".parse()?)?, tree);

        assert!(other.path.join("work").is_file());
        assert!(other.git_dir.join("HEAD").is_file());
        Ok(())
    }

    #[test]
    fn a_worktree_locked_for_another_reason_is_not_taken_for_a_half_made_one() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        half_made(&main, &tree)?;
        fs::write(tree.git_dir.join("locked"), "on a removable disk\n")?;
        fs::write(tree.path.join("work"), "kept\n")?;

        let refused = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        assert!(
            matches!(&refused, Err(WorktreeError::Unfinished { .. })),
            "{refused:?}"
        );
        assert!(tree.path.join("work").is_file());
        assert!(tree.git_dir.join("HEAD").is_file());
        Ok(())
    }

    /// The locked entry names the folder, but the folder belongs to another
    /// worktree the operator put there.
    #[test]
    fn a_folder_that_belongs_to_another_entry_outlives_the_half_made_one() -> TestResult {
        let (_root, main, tree, other) = trees()?;
        half_made(&main, &tree)?;
        fs::write(
            tree.path.join(".git"),
            format!("gitdir: {}\n", other.git_dir.display()),
        )?;
        fs::write(tree.path.join("work"), "kept\n")?;

        let refused = ensure(&main, &tree.path, &"ABC-0001".parse()?);

        assert!(refused.is_err(), "{refused:?}");
        assert!(tree.path.join("work").is_file());
        assert!(!tree.git_dir.exists(), "the half-made entry goes");
        Ok(())
    }

    /// git was killed while it made the branch.
    #[test]
    fn a_branch_that_cannot_be_deleted_keeps_the_start_record_and_names_the_lock() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let task: TaskKey = "ABC-0001".parse()?;
        half_made(&main, &tree)?;
        let lock = main.join(".git/packed-refs.lock");
        fs::write(&lock, "")?;

        for _ in 0..2 {
            let refused = ensure(&main, &tree.path, &task).unwrap_err();
            assert!(
                refused.to_string().contains("packed-refs.lock"),
                "{refused}"
            );
        }

        fs::remove_file(&lock)?;
        assert_eq!(ensure(&main, &tree.path, &task)?, tree);
        Ok(())
    }

    /// The branch the killed git started stands with no worktree, or the
    /// operator has checked it out elsewhere.
    #[test]
    fn a_branch_a_stopped_hub_left_is_removed_unless_a_worktree_has_it() -> TestResult {
        for elsewhere in [false, true] {
            let root = tempfile::tempdir()?;
            let main = plain_root(&root)?.join("main");
            repository(&main, "main")?;
            let head = fs::read_to_string(main.join(".git/refs/heads/main"))?;
            for (field, value) in [("branch", "main-abc-0001"), ("started", head.trim())] {
                let name = format!("eawf-worktree.abc-0001.{field}");
                git(&main, &["config", &name, value])?;
            }
            git(&main, &["branch", "main-abc-0001"])?;
            if elsewhere {
                git(
                    &main,
                    &["worktree", "add", "--quiet", "mine", "main-abc-0001"],
                )?;
            }

            let path = main.join("trees").join("abc-0001");
            let made = ensure(&main, &path, &"ABC-0001".parse()?);

            assert_eq!(made.is_ok(), !elsewhere, "{made:?}");
            assert!(main.join(".git/refs/heads/main-abc-0001").is_file());
        }
        Ok(())
    }

    /// The first call waits in its checkout for the attributes while the
    /// second one begins.
    #[cfg(unix)]
    #[test]
    fn a_call_for_a_worktree_in_the_making_waits_for_it() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        let path = main.join("trees").join("abc-0001");
        fs::create_dir_all(main.join(".git/info"))?;
        let attributes = main.join(".git/info/attributes");
        fifo(&attributes)?;
        let call = || {
            let (main, path) = (main.clone(), path.clone());
            let task: TaskKey = "ABC-0001".parse()?;
            Ok::<_, Box<dyn Error>>(std::thread::spawn(move || {
                let made = ensure_within(&main, &path, &task, Duration::from_secs(20));
                if made.is_ok() {
                    let _ = fs::write(path.join("work"), "kept\n");
                }
                made
            }))
        };

        let first = call()?;
        // This open returns once the first checkout reads.
        let writer = fs::OpenOptions::new().write(true).open(&attributes)?;
        // A hub killed now leaves a tree without its files, which the next
        // one knows by these two.
        assert!(!path.join("file").exists());
        assert!(linked(&main).join("abc-0001/locked").is_file());
        git(
            &main,
            &["config", "--get", "eawf-worktree.abc-0001.started"],
        )?;
        let second = call()?;
        // What a second call would do to the first one's worktree, it does
        // within this time; one that waited for the worktree's lock alone
        // would be refused by then.
        std::thread::sleep(super::HELD_WAIT + Duration::from_secs(1));
        fs::remove_file(&attributes)?;
        drop(writer);

        let first = first.join().map_err(|_| "the first call panicked")??;
        let second = second.join().map_err(|_| "the second call panicked")??;
        assert_eq!(first, second);
        assert!(path.join("file").is_file() && path.join("work").is_file());
        assert!(
            git(
                &main,
                &["config", "--get", "eawf-worktree.abc-0001.started"]
            )
            .is_err(),
            "no record is left"
        );
        Ok(())
    }

    /// git reads none of these, and git-annex makes such a link.
    #[cfg(unix)]
    #[test]
    fn a_link_git_does_not_read_and_the_operators_worktree_are_left_alone() -> TestResult {
        let (root, main, tree, _other) = trees()?;
        // One beside the Task worktrees, and one with a Task's name.
        for (path, branch) in [("trees/mine", "mine"), ("own/abc-0002", "own")] {
            git(&main, &["worktree", "add", "--quiet", "-b", branch, path])?;
        }
        let mine = linked(&main).join("mine");
        let own = linked(&main).join("abc-00021");
        let target = plain_root(&root)?.join("objects");
        fs::create_dir(&target)?;
        let kept = [
            tree.git_dir.join("annex"),
            mine.join("annex"),
            mine.join("rebase-merge"),
            own.join("rebase-merge"),
        ];
        for link in &kept {
            std::os::unix::fs::symlink(&target, link)?;
        }
        let path = main.join("trees").join("abc-0003");

        ensure(&main, &path, &"ABC-0003".parse()?)?;

        for link in &kept {
            assert_eq!(fs::read_link(link)?, target, "{}", link.display());
        }
        Ok(())
    }

    /// One thread swaps the folder for a link to one outside the repository
    /// for as long as the other one sets files aside in it.
    #[cfg(unix)]
    #[test]
    fn a_swapped_link_leads_the_quarantine_nowhere() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (root, main, tree, _other) = trees()?;
        let outside = plain_root(&root)?.join("outside");
        let folder = tree.git_dir.join("rebase-merge");
        let spare = plain_root(&root)?.join("spare");
        for made in [&outside, &spare] {
            fs::create_dir(made)?;
            fifo(&made.join("head-name"))?;
        }
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o750))?;
        let done = Arc::new(AtomicBool::new(false));
        let swaps = {
            let (outside, folder, spare) = (outside.clone(), folder.clone(), spare.clone());
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let aside = spare.join("head-name.quarantined");
                let pause = || std::thread::sleep(Duration::from_micros(20));
                while !done.load(Ordering::Relaxed) {
                    let _ = fs::rename(&spare, &folder);
                    pause();
                    let _ = fs::rename(&folder, &spare);
                    let _ = std::os::unix::fs::symlink(&outside, &folder);
                    pause();
                    let _ = fs::remove_file(&folder);
                    let _ = fs::rename(&aside, spare.join("head-name"));
                }
            })
        };
        let path = main.join("trees").join("abc-0003");
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < end && outside.join("head-name").exists() {
            // One that is swapped away between two looks may be refused.
            let _ = super::set_aside_blockers(&main, &path);
        }
        done.store(true, Ordering::Relaxed);
        swaps.join().map_err(|_| "the swapping thread panicked")?;

        let names: Vec<_> = fs::read_dir(&outside)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(names, ["head-name"]);
        Ok(())
    }

    /// git names the worktree by its path with links resolved.
    #[cfg(unix)]
    #[test]
    fn an_unfinished_worktree_named_through_a_link_is_made_anew() -> TestResult {
        let (root, main, tree, other) = trees()?;
        let link = plain_root(&root)?.join("link");
        std::os::unix::fs::symlink(&main, &link)?;
        let task: TaskKey = "ABC-0001".parse()?;
        let path = link.join("trees").join("abc-0001");
        half_made(&main, &tree)?;
        fs::remove_file(path.join("file"))?;

        ensure(&link, &path, &task)?;
        assert!(path.join("file").is_file(), "the tree is whole");
        assert!(other.git_dir.join("HEAD").is_file(), "the other one stays");
        assert_eq!(fs::read_dir(linked(&main))?.count(), 2);
        Ok(())
    }

    #[test]
    fn a_branch_that_was_there_outlives_the_worktree_that_was_not_made() -> TestResult {
        for with_commit in [true, false] {
            branch_outlives(with_commit)?;
        }
        Ok(())
    }

    /// Checks that a branch with the name of the Task's, one commit ahead of
    /// the main checkout or at its commit, is kept.
    fn branch_outlives(with_commit: bool) -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "main")?;
        git(&main, &["checkout", "--quiet", "-b", "main-abc-0001"])?;
        if with_commit {
            git(&main, &["commit", "--quiet", "--allow-empty", "-m", "two"])?;
        }
        git(&main, &["checkout", "--quiet", "main"])?;
        let branch = main.join(".git/refs/heads/main-abc-0001");
        let head = fs::read_to_string(&branch)?;
        let path = main.join("trees").join("abc-0001");
        let task: TaskKey = "ABC-0001".parse()?;

        // The second call finds what the first left.
        for _ in 0..2 {
            let refused = ensure(&main, &path, &task);
            assert!(
                matches!(&refused, Err(WorktreeError::BranchExists { branch })
                    if branch == "main-abc-0001"),
                "{refused:?}"
            );
            assert_eq!(fs::read_to_string(&branch)?, head);
            assert!(!path.exists());
        }
        Ok(())
    }

    /// git connects to a socket and never opens one as a file.
    #[cfg(unix)]
    #[test]
    fn the_socket_of_the_file_system_monitor_is_no_tampering() -> TestResult {
        let (root, main, tree, _other) = trees()?;
        // The path in the git directory is too long to bind on macOS.
        let short = plain_root(&root)?.join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&short)?;
        fs::rename(&short, tree.git_dir.join("fsmonitor--daemon.ipc"))?;
        verify_pointers(&tree, &main)?;
        assert_eq!(ensure(&main, &tree.path, &"ABC-0001".parse()?)?, tree);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_the_git_directory_of_a_submodule_is_refused() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let module = tree.git_dir.join("modules/lib");
        fs::create_dir_all(module.join("hooks"))?;
        fs::write(module.join("HEAD"), "ref: refs/heads/main\n")?;
        // git runs a hook and does not read it, so a hook may be a link.
        std::os::unix::fs::symlink("/bin/true", module.join("hooks/pre-commit"))?;
        verify_pointers(&tree, &main)?;

        fifo(&module.join("HEAD"))?;
        refused(&tree, &main, &module.join("HEAD"))
    }

    #[test]
    fn a_pointer_file_too_long_to_be_one_is_refused() -> TestResult {
        let (_root, main, tree, _other) = trees()?;
        let commondir = tree.git_dir.join("commondir");
        let long = format!("{}../..", "./".repeat(1 << 20));
        fs::write(&commondir, long)?;
        refused(&tree, &main, &commondir)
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
        refused(&tree, &main, &config)?;

        // A Run may write one that fills the hub's memory.
        fs::write(&config, " ".repeat(64 * 1024 + 1))?;
        let refused = verify_pointers(&tree, &main);
        assert!(
            matches!(
                &refused,
                Err(WorktreeError::Redirected { found, .. })
                    if found.ends_with("holds more than 65536 bytes")
            ),
            "{refused:?}"
        );
        Ok(())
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
