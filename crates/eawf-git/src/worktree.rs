//! The linked worktree of one Task: its branch, named after the branch the
//! main checkout had checked out when the worktree was made, and its folder.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eawf_layout::Repo;
use eawf_model::keys::{RunKey, TaskKey};
use eawf_platform::read;
use eawf_platform::replace::{sync_names, write_private};

use crate::closed;
use crate::commit;
use crate::hold;
use crate::land::{self, Unsynced};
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
    /// What stands where the worktree of an audit, or its branch, would be
    /// made is not one eawf made for it.
    #[error(
        "{what} is in the way of an audit and was not made by eawf for it; move or rename it, then try again"
    )]
    InTheWay {
        /// The folder or the branch.
        what: String,
    },
    /// The worktree of an audit, in which nothing may be changed, was.
    #[error("the worktree {} of an audit was changed: {found}; save what is needed of it, run git worktree remove --force on it and delete its branch, then try again", .path.display())]
    Changed {
        /// The worktree's folder.
        path: PathBuf,
        /// The first change found.
        found: String,
    },
    /// A file of the worktree or its branch changed while the worktree was to
    /// start over.
    #[error("the files or the branch of the worktree {} changed meanwhile, so nothing of it was replaced", .path.display())]
    Edited {
        /// The worktree's folder.
        path: PathBuf,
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
/// The mark is on the disk when this returns, so it outlasts a loss of power.
///
/// # Errors
///
/// Returns the file system's error.
pub fn leave(path: &Path, why: &str) -> io::Result<()> {
    let text = format!("{why}; {}", take_up_hint(path));
    write_private(&left_file(path), text.as_bytes())?;
    path.parent().map_or(Ok(()), sync_names)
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

/// Makes the worktree `path` of an audit at `commit`, on the new branch
/// `<milestone>-<name of the folder>`, where `milestone` is the branch whose
/// commits are audited: `feature/eawf-v0.1-audit-bat-0001` for the folder
/// `audit-bat-0001`. No hook and no filter runs, as [`ensure`] says.
///
/// What an audit that did not end left there is removed first. It is taken
/// for that only when git lists the worktree at `path`, with that branch
/// checked out, no file changed and no commit of its own.
///
/// # Errors
///
/// Returns [`WorktreeError::InTheWay`] when anything else has the folder or
/// the branch, and [`WorktreeError::Changed`] when the worktree of an earlier
/// audit holds changes; neither is touched. Otherwise as [`ensure`]; what a
/// failed call made is removed.
pub fn make_audit(
    main: &Path,
    path: &Path,
    milestone: &str,
    commit: &str,
) -> Result<TaskWorktree, WorktreeError> {
    let name = audit_name(path);
    let branch = format!("{milestone}-{name}");
    let _alone = Alone::with(main, &name);
    is_unused(path)?;
    clear_audit(main, path, &branch, milestone, commit)?;
    let adding = Alone::with(main, ADDING);
    set_aside_blockers(main, path)?;
    let reason = audit_reason(&name);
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
    let added = closed::making(path, main, &add, ADD_LIMIT);
    drop(adding);
    let made = added.map_err(WorktreeError::from).and_then(|_| {
        no_config(main, path)?;
        closed::checked(path, &["read-tree", "--reset", "-u", commit], ADD_LIMIT)?;
        at_start(path, commit, ADD_LIMIT)?;
        let tree = TaskWorktree {
            path: path.to_path_buf(),
            branch: branch.clone(),
            git_dir: listed_git_dir(main, path)?,
        };
        verify_pointers(&tree, main)?;
        let lock = tree.git_dir.join(LOCKED);
        fs::remove_file(&lock).map_err(|error| WorktreeError::Unfinished {
            path: lock,
            detail: error.to_string(),
        })?;
        Ok(tree)
    });
    let failed = match made {
        Ok(tree) => return Ok(tree),
        // A process of the call may still write there; the next call waits.
        Err(failed @ WorktreeError::Git(GitError::TimedOut { gone: false, .. })) => {
            return Err(failed);
        }
        Err(failed) => failed,
    };
    // The branch was not there before, so it is of this call.
    let cleared = match audit_entry(main, path) {
        Some(entry) => discard_audit(main, path, &entry, &branch, Some(commit)),
        None => drop_branch(main, &branch, commit),
    };
    Err(match cleared {
        Ok(()) => failed,
        Err(left) => WorktreeError::NotCleared {
            path: path.to_path_buf(),
            failed: Box::new(failed),
            left: Box::new(left),
        },
    })
}

/// Removes the worktree `tree` of an audit, which [`make_audit`] made at
/// `commit` in the repository of `main`, and its branch. Files the
/// repository ignores go with it.
///
/// # Errors
///
/// Returns [`WorktreeError::Changed`], with nothing removed, when a file or
/// the branch was changed, and otherwise as [`verify_pointers`] and
/// [`WorktreeError::Unfinished`] when a folder cannot be removed, which the
/// next [`make_audit`] tries again.
pub fn remove_audit(main: &Path, tree: &TaskWorktree, commit: &str) -> Result<(), WorktreeError> {
    let _alone = Alone::with(main, &audit_name(&tree.path));
    is_unused(&tree.path)?;
    unchanged(main, tree, commit)?;
    discard_audit(main, &tree.path, &tree.git_dir, &tree.branch, Some(commit))
}

/// Removes the worktree at `path` of an audit whose hub is gone, and its
/// branch, whatever the gates of that audit changed in its files. It is taken
/// for one only when git lists it at `path` with the branch [`make_audit`]
/// gives it for `milestone` checked out. Anything else there is left as it is,
/// and so is one removed or made in part, which the next [`make_audit`] clears.
///
/// # Errors
///
/// Returns [`WorktreeError::InTheWay`], with nothing removed, when the branch
/// has a commit that is not on `milestone`, [`WorktreeError::Redirected`] when
/// a pointer file was changed and otherwise as [`remove_audit`].
pub fn remove_left_audit(main: &Path, path: &Path, milestone: &str) -> Result<(), WorktreeError> {
    let name = audit_name(path);
    let branch = format!("{milestone}-{name}");
    let _alone = Alone::with(main, &name);
    is_unused(path)?;
    let Some(entry) = audit_entry(main, path).filter(|entry| !is_audit_locked(entry, path)) else {
        return Ok(());
    };
    if head_on(&entry, &branch).is_err() || fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let tree = TaskWorktree {
        path: path.to_path_buf(),
        branch,
        git_dir: entry,
    };
    verify_pointers(&tree, main)?;
    let reference = format!("{HEADS}{}", tree.branch);
    let at = repo::branch_commit(main, &reference, run::CALL_LIMIT)?;
    if let Some(at) = &at
        && !is_ancestor(main, at, &format!("{HEADS}{milestone}"))?
    {
        return Err(WorktreeError::InTheWay {
            what: format!("the branch '{}'", tree.branch),
        });
    }
    discard_audit(main, path, &tree.git_dir, &tree.branch, at.as_deref())
}

/// Returns the name of the folder `path` of an audit's worktree.
fn audit_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// The reason the worktree `name` of an audit is locked for while it is made
/// or removed, as [`lock_reason`] is for a Task's.
fn audit_reason(name: &str) -> String {
    format!("eawf is making the worktree of {name}")
}

/// Waits until no git of this or an earlier hub works on the worktree `path`.
///
/// # Errors
///
/// Returns [`WorktreeError::Held`] when one still does and
/// [`WorktreeError::Git`] when the lock cannot be looked at.
fn is_unused(path: &Path) -> Result<(), WorktreeError> {
    if hold::is_free(path, HELD_WAIT)? {
        return Ok(());
    }
    Err(WorktreeError::Held {
        path: path.to_path_buf(),
    })
}

/// Returns the git directory of the worktree git has listed at `path`, or
/// that an audit left there before git wrote whose it is.
fn audit_entry(main: &Path, path: &Path) -> Option<PathBuf> {
    linked_entries(main).find(|entry| {
        is_named_for(entry, path)
            && (lists(entry, path) || (is_audit_locked(entry, path) && is_of(entry, path)))
    })
}

/// Whether `entry` is locked for the [`audit_reason`] of the worktree `path`.
fn is_audit_locked(entry: &Path, path: &Path) -> bool {
    let reason = audit_reason(&audit_name(path));
    matches!(pointer(&entry.join(LOCKED), &reason), Ok(found) if found == reason)
}

/// Removes the worktree `path` and the branch `branch` of an earlier audit
/// of `milestone`, so that the next one can be made at `commit`.
///
/// # Errors
///
/// As [`make_audit`] for what is not such a worktree.
fn clear_audit(
    main: &Path,
    path: &Path,
    branch: &str,
    milestone: &str,
    commit: &str,
) -> Result<(), WorktreeError> {
    let folder = || WorktreeError::InTheWay {
        what: format!("the folder {}", path.display()),
    };
    let named = || WorktreeError::InTheWay {
        what: format!("the branch '{branch}'"),
    };
    let reference = format!("{HEADS}{branch}");
    let at = repo::branch_commit(main, &reference, run::CALL_LIMIT)?;
    let Some(entry) = audit_entry(main, path) else {
        // git takes an empty folder for the worktree.
        if fs::symlink_metadata(path).is_ok() && fs::remove_dir(path).is_err() {
            return Err(folder());
        }
        return at.map_or(Ok(()), |_| Err(named()));
    };
    // No commit of anybody is lost with the branch.
    if let Some(at) = &at
        && at != commit
        && !is_ancestor(main, at, &format!("{HEADS}{milestone}"))?
    {
        return Err(named());
    }
    if !is_audit_locked(&entry, path) {
        if head_on(&entry, branch).is_err() {
            return Err(folder());
        }
        if fs::symlink_metadata(path).is_ok() {
            let tree = TaskWorktree {
                path: path.to_path_buf(),
                branch: branch.to_owned(),
                git_dir: listed_git_dir(main, path)?,
            };
            unchanged(main, &tree, at.as_deref().unwrap_or(commit))?;
        }
    } else if at.is_some() && is_checked_out_beside(main, &entry, branch) {
        return Err(named());
    }
    discard_audit(main, path, &entry, branch, at.as_deref())?;
    if fs::symlink_metadata(path).is_ok() {
        return Err(folder());
    }
    Ok(())
}

/// Whether the main checkout or a linked worktree other than that of `entry`
/// has `branch` checked out.
fn is_checked_out_beside(main: &Path, entry: &Path, branch: &str) -> bool {
    std::iter::once(main.join(".git"))
        .chain(linked_entries(main))
        .any(|git_dir| git_dir != entry && head_on(&git_dir, branch).is_ok())
}

/// Whether `commit` is in the history of `of`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot tell.
fn is_ancestor(main: &Path, commit: &str, of: &str) -> Result<bool, GitError> {
    let args = ["merge-base", "--is-ancestor", commit, of];
    let output = run::decoded(&closed::closed(main, &args, run::CALL_LIMIT)?);
    match output.status {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(run::failed(&args, &output)),
    }
}

/// Checks that the worktree `tree` of an audit, its branch and its pointer
/// files are as [`make_audit`] left them at `commit`. A file the repository
/// ignores is no change.
///
/// # Errors
///
/// As [`remove_audit`].
fn unchanged(main: &Path, tree: &TaskWorktree, commit: &str) -> Result<(), WorktreeError> {
    let changed = |found: String| WorktreeError::Changed {
        path: tree.path.clone(),
        found,
    };
    // Before any git runs in the worktree.
    verify_pointers(tree, main)?;
    let reference = format!("{HEADS}{}", tree.branch);
    let at = repo::branch_commit(main, &reference, run::CALL_LIMIT)?;
    if at.as_deref() != Some(commit) {
        let at = at.unwrap_or_else(|| "no commit".to_owned());
        return Err(changed(format!("its branch is at {at}")));
    }
    for args in [
        &["diff", "--name-only", "-z", commit][..],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        let files = closed::checked(&tree.path, args, ADD_LIMIT)?;
        if let Some(file) = files.split('\0').find(|file| !file.is_empty()) {
            let file = file.escape_debug().take(FOUND_CHARS).collect::<String>();
            return Err(changed(format!("the file {file}")));
        }
    }
    Ok(())
}

/// Removes the worktree of an audit at `path`, whose git directory is
/// `entry`, and its branch `branch` when it is at the commit `at`. It is
/// locked first, so that one removed in part is known as one.
///
/// # Errors
///
/// Returns [`WorktreeError::Unfinished`] when a folder cannot be removed and
/// [`WorktreeError::Git`] when the branch cannot.
fn discard_audit(
    main: &Path,
    path: &Path,
    entry: &Path,
    branch: &str,
    at: Option<&str>,
) -> Result<(), WorktreeError> {
    // A call that adds another worktree reads every entry.
    let _adding = Alone::with(main, ADDING);
    let lock = entry.join(LOCKED);
    fs::write(&lock, audit_reason(&audit_name(path))).map_err(|error| WorktreeError::Write {
        file: lock,
        detail: error.to_string(),
    })?;
    if let Some(at) = at {
        drop_branch(main, branch, at)?;
    }
    let named = own_git_dir(main, path)?;
    if named.is_some() && named == fs::canonicalize(entry).ok() {
        remove_but_last(path, ".git")?;
    }
    remove_but_last(entry, LOCKED)?;
    // git makes the folder before it writes anything in it.
    let _ = fs::remove_dir(path);
    Ok(())
}

/// Deletes the branch `branch` of an audit when it is there, and only at the
/// commit `at`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot, as for a branch that moved.
fn drop_branch(main: &Path, branch: &str, at: &str) -> Result<(), WorktreeError> {
    let reference = format!("{HEADS}{branch}");
    if repo::branch_commit(main, &reference, run::CALL_LIMIT)?.is_some() {
        let args = ["update-ref", "-d", &reference, at];
        closed::checked(main, &args, run::CALL_LIMIT)?;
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

/// The folder of the references that keep the work of a Task which did not
/// apply on the branch of its Milestone, by Task and by Run.
const KEPT_REFS: &str = "refs/eawf/kept/";

/// The folder of the references that name the commit such work was merged into,
/// named as those of [`KEPT_REFS`].
const ONTO_REFS: &str = "refs/eawf/onto/";

/// Returns the reference that keeps what `task` had after its Run `run`, which
/// [`merge_again`] took from its branch.
#[must_use]
pub fn kept_ref(task: &TaskKey, run: &RunKey) -> String {
    format!("{KEPT_REFS}{task}/{run}")
}

/// The options of `git diff` that make a patch, before the commit it is taken
/// against. They pin it to the form `git apply` reads, whatever the operator's
/// `diff.*` and `color.*` settings ask for; [`closed::closed`] pins the two
/// settings that have no option.
pub const PATCH: [&str; 12] = [
    "diff",
    "--binary",
    "--no-color",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--unified=3",
    "--inter-hunk-context=0",
    "--no-renames",
    "--no-relative",
    "--ws-error-highlight=none",
    "--output-indicator-context= ",
    // It turns `diff.orderFile` off.
    "-O/dev/null",
];

/// How many paths one git call is given, well below every system's limit on
/// the length of a command line.
const PATHS_PER_CALL: usize = 200;

/// The work in a Task's worktree that [`merge_again`] would take out of it and
/// that no Run did: what the operator committed or changed there since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Strays {
    /// The commit the Task branch is at.
    pub head: String,
    /// The reference that keeps that commit, unless it is one of the hub's.
    pub kept: Option<String>,
    /// The tracked files that are neither as in `head` nor as a stopped merge
    /// left them, as a patch on `head`; empty when there is none.
    pub changed: Vec<u8>,
    /// Those whose staged version is another one than the file, as a patch on
    /// `head` too.
    pub staged: Vec<u8>,
}

/// Looks for the work in the worktree `path` of `task` that [`merge_again`]
/// with the same arguments would take out of it. A commit on the Task branch
/// that is neither `tip` nor in what a stopped merge was made on gets the
/// reference `refs/eawf/kept/<TASK>-<commit>`. The patches are for the caller
/// to keep. No file and no branch is changed.
///
/// # Errors
///
/// As [`merge_again`].
pub fn strays(
    main: &Path,
    path: &Path,
    (task, run): (&TaskKey, &RunKey),
    tip: &str,
    gone: bool,
) -> Result<Strays, WorktreeError> {
    let (tree, _held) = unused(main, path, task, gone)?;
    let stopped = Stopped::read(main, (task, run), tip)?;
    let (head, changed, staged) = look(&tree, stopped.as_ref())?;
    // A merge that was stopped twice may have moved it to an earlier commit of
    // the branch than the last one.
    let is_own = head == tip
        || match &stopped {
            Some(stopped) => is_ancestor(main, &head, &stopped.onto)?,
            None => false,
        };
    let kept = (!is_own)
        .then(|| keep_stray(main, task, &head, tip))
        .transpose()?;
    Ok(Strays {
        head,
        kept,
        changed,
        staged,
    })
}

/// Keeps `commit`, which was on the branch of `task` and which no Run made, for
/// the time after its branch leaves it, a loss of power included. `base` is the
/// commit of the hub that the branch was at, which is on the disk already.
///
/// Returns the reference that names it, `refs/eawf/kept/<TASK>-<commit>`.
///
/// # Errors
///
/// Returns [`WorktreeError::Git`] when git cannot write the reference and
/// [`WorktreeError::Write`] when what it keeps or a folder above it cannot be
/// synced.
pub fn keep_stray(
    main: &Path,
    task: &TaskKey,
    commit: &str,
    base: &str,
) -> Result<String, WorktreeError> {
    let name = format!("{KEPT_REFS}{task}-{commit}");
    keep(main, &name, commit, base)?;
    Ok(name)
}

/// Has the reference `name` of the repository of `main` name `commit`. Both are
/// on the disk when this returns, with what the commit has and `base` has not,
/// as a worktree loses what it keeps next.
///
/// # Errors
///
/// Returns [`WorktreeError::Git`] when git cannot write it and
/// [`WorktreeError::Write`] when an object or a folder cannot be synced.
fn keep(main: &Path, name: &str, commit: &str, base: &str) -> Result<(), WorktreeError> {
    land::sync_objects(main, commit, base).map_err(|error| match error {
        Unsynced::Git(error) => WorktreeError::Git(error),
        Unsynced::File(file, error) => WorktreeError::Write {
            file,
            detail: error.to_string(),
        },
    })?;
    closed::checked(main, &["update-ref", name, commit], run::CALL_LIMIT)?;
    // git syncs the file and none of the folders, some of which it may have
    // made. With references in a table there are none.
    let git_dir = main.join(".git");
    for folder in Path::new(name).ancestors().skip(1) {
        let folder = git_dir.join(folder);
        match sync_names(&folder) {
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(WorktreeError::Write {
                    file: folder,
                    detail: error.to_string(),
                });
            }
            Ok(()) | Err(_) => {}
        }
    }
    Ok(())
}

/// Returns the references that [`keep_stray`] made for commits on the branch of
/// `task`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list them.
pub fn stray_refs(main: &Path, task: &TaskKey) -> Result<Vec<String>, GitError> {
    let all = format!("{KEPT_REFS}{task}-*");
    let args = ["for-each-ref", "--format=%(refname)", &all];
    let listed = run::checked(main, &args)?;
    Ok(listed.lines().map(str::to_owned).collect())
}

/// What a call of [`merge_again`] that was stopped may have left.
struct Stopped {
    /// The commit it merged into.
    onto: String,
    /// The tree of the merge.
    files: String,
}

impl Stopped {
    /// Reads what there is of the merge of `tip`, the work of the Run `run` of
    /// `task`; `None` when none began.
    ///
    /// # Errors
    ///
    /// Returns [`GitError`] when git cannot tell.
    fn read(
        main: &Path,
        (task, run): (&TaskKey, &RunKey),
        tip: &str,
    ) -> Result<Option<Self>, GitError> {
        let name = format!("{ONTO_REFS}{task}/{run}");
        let Some(onto) = repo::branch_commit(main, &name, run::CALL_LIMIT)? else {
            return Ok(None);
        };
        let (files, _) = merged(main, &onto, tip)?;
        Ok(Some(Self { onto, files }))
    }
}

/// Returns the worktree `path` of `task` once no git is at work in it, and
/// keeps every Run out of it. `gone` is as for [`merge_again`].
///
/// # Errors
///
/// Returns [`WorktreeError::Held`] and the refusals of [`ensure`].
fn unused(
    main: &Path,
    path: &Path,
    task: &TaskKey,
    gone: bool,
) -> Result<(TaskWorktree, hold::Hold), WorktreeError> {
    let tree = ensure(main, path, task)?;
    let held = hold::hold(path)?;
    if gone {
        // No git of eawf is at work on it either, as `ensure` found.
        clear_own_locks(&tree);
    }
    if own_lock(&tree).is_some() {
        return Err(WorktreeError::Held {
            path: path.to_path_buf(),
        });
    }
    Ok((tree, held))
}

/// Returns the commit the branch of `tree` is at, and the patches
/// [`Strays::changed`] and [`Strays::staged`] of what its files and its index
/// hold that neither this commit nor what was `stopped` has.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot tell.
fn look(
    tree: &TaskWorktree,
    stopped: Option<&Stopped>,
) -> Result<(String, Vec<u8>, Vec<u8>), GitError> {
    let root = tree.path.as_path();
    unmark(root)?;
    let branch = format!("{HEADS}{}^{{commit}}", tree.branch);
    let head = closed::checked(root, &["rev-parse", "--verify", &branch], run::CALL_LIMIT)?;
    let head = head.trim();
    let names = |more: &[&str]| {
        let args = ["diff", "--name-only", "--no-renames", "-z"];
        commit::printed(root, &[&args[..], more, &["--"]].concat())
    };
    // A path that is as in one of them holds nothing new.
    let new = |more: &[&str]| -> Result<BTreeSet<Vec<u8>>, GitError> {
        let mut new = names(&[more, &[head]].concat())?;
        if let Some(stopped) = stopped {
            let other = names(&[more, &[&*stopped.files]].concat())?;
            new.retain(|name| other.contains(name));
        }
        Ok(new)
    };
    let patch = |more: &[&str], names: &BTreeSet<Vec<u8>>| -> Result<Vec<u8>, GitError> {
        let names: Vec<OsString> = names.iter().map(|name| closed::os_name(name)).collect();
        let before = [&["--literal-pathspecs"], &PATCH[..], more, &[head, "--"]].concat();
        let mut patch = Vec::new();
        for some in names.chunks(PATHS_PER_CALL) {
            let args = before.iter().map(OsStr::new);
            let args: Vec<&OsStr> = args.chain(some.iter().map(OsString::as_os_str)).collect();
            let output = closed::closed(root, &args, run::CALL_LIMIT)?;
            if !output.status.success() {
                return Err(run::failed(&before, &run::decoded(&output)));
            }
            patch.extend(output.stdout);
        }
        Ok(patch)
    };
    // The index holds no version of its own of a path in conflict.
    let of_index = ["--cached", "--diff-filter=u"];
    let mut staged = new(&of_index)?;
    if !staged.is_empty() {
        let other = names(&[])?;
        staged.retain(|name| other.contains(name));
    }
    let staged = patch(&of_index, &staged)?;
    let changed = patch(&[], &new(&[])?)?;
    Ok((head.to_owned(), changed, staged))
}

/// Takes the marks out of the index of the worktree `root` that have git pass
/// over a changed file.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list or change them.
fn unmark(root: &Path) -> Result<(), GitError> {
    let listed = commit::printed(root, &["ls-files", "-v", "-z"])?;
    // A small letter says that a file is taken for unchanged, and an `S` that
    // it is left out.
    let marked: Vec<OsString> = listed
        .iter()
        .filter(|line| {
            line.first()
                .is_some_and(|tag| *tag == b'S' || tag.is_ascii_lowercase())
        })
        .filter_map(|line| Some(closed::os_name(line.get(2..)?)))
        .collect();
    for some in marked.chunks(PATHS_PER_CALL) {
        for mark in ["--no-assume-unchanged", "--no-skip-worktree"] {
            let args = ["update-index", mark, "--"].map(OsStr::new);
            let args: Vec<&OsStr> = args
                .into_iter()
                .chain(some.iter().map(OsString::as_os_str))
                .collect();
            closed::checked(root, &args, run::CALL_LIMIT)?;
        }
    }
    Ok(())
}

/// What the worktree got of a path that git could not merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stands {
    /// Both versions, with conflict markers.
    Marked,
    /// The version of the branch.
    Branch,
    /// The version of the branch, and the Task had deleted the file.
    BranchOverDeletion,
    /// The version of the Task, and the branch had deleted the file.
    TaskOverDeletion,
    /// The version of the Task.
    Task,
    /// No file.
    Nothing,
}

/// A path that git could not merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflicted {
    /// The path from the root of the repository, as the bytes git names it
    /// with.
    pub path: Vec<u8>,
    /// What the worktree got of it.
    pub stands: Stands,
}

/// Merges the commit `tip` into the commit `onto` in the repository of `main`
/// and returns the tree, which holds the conflict markers, with each conflicted
/// path and the objects of the branch and of the Task there.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot merge them.
fn merged(main: &Path, onto: &str, tip: &str) -> Result<(String, Sides), GitError> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--no-messages",
        "-z",
        onto,
        tip,
    ];
    let output = closed::closed(main, &args, run::CALL_LIMIT)?;
    let failed = || run::failed(&args, &run::decoded(&output));
    // It exits 1 for a conflict.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(failed());
    }
    let mut parts = output.stdout.split(|byte| *byte == 0);
    let tree = parts.next().unwrap_or_default();
    let tree = String::from_utf8_lossy(tree).trim().to_owned();
    if tree.is_empty() {
        return Err(failed());
    }
    let mut sides = Sides::new();
    for (stage, path) in parts.filter_map(entry) {
        let [_, object, number] = stage.as_slice() else {
            continue;
        };
        let (ours, theirs) = sides.entry(path).or_default();
        match number.as_str() {
            "2" => *ours = Some(object.clone()),
            "3" => *theirs = Some(object.clone()),
            _ => {}
        }
    }
    Ok((tree, sides))
}

/// The objects of the branch and of the Task at each conflicted path.
type Sides = BTreeMap<Vec<u8>, (Option<String>, Option<String>)>;

/// The words before the tab of `line`, as git lists an object, and the path
/// after it; `None` for a line of another form.
fn entry(line: &[u8]) -> Option<(Vec<String>, Vec<u8>)> {
    let tab = line.iter().position(|byte| *byte == b'\t')?;
    let words = String::from_utf8_lossy(&line[..tab]);
    let words = words.split(' ').map(str::to_owned).collect();
    Some((words, line[tab + 1..].to_vec()))
}

/// The object at each path of the tree `tree` in the repository of `main`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list them.
fn objects(main: &Path, tree: &str) -> Result<BTreeMap<Vec<u8>, String>, GitError> {
    let args = ["ls-tree", "-r", "-z", "--full-tree", tree];
    let output = closed::closed(main, &args, run::CALL_LIMIT)?;
    if !output.status.success() {
        return Err(run::failed(&args, &run::decoded(&output)));
    }
    let lines = output.stdout.split(|byte| *byte == 0).filter_map(entry);
    Ok(lines
        .filter_map(|(words, path)| Some((path, words.into_iter().nth(2)?)))
        .collect())
}

/// Returns each path that git could not merge when [`merge_again`] started
/// `task` over after its Run `run`; none when it did not.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot tell.
pub fn conflicted(main: &Path, task: &TaskKey, run: &RunKey) -> Result<Vec<Conflicted>, GitError> {
    let at = |folder: &str| {
        let name = format!("{folder}{task}/{run}");
        repo::branch_commit(main, &name, run::CALL_LIMIT)
    };
    let (Some(onto), Some(tip)) = (at(ONTO_REFS)?, at(KEPT_REFS)?) else {
        return Ok(Vec::new());
    };
    let (tree, sides) = merged(main, &onto, &tip)?;
    let objects = objects(main, &tree)?;
    let of = |(path, (ours, theirs)): (Vec<u8>, (Option<String>, Option<String>))| {
        let found = objects.get(&path);
        let stands = match (found, &ours, &theirs) {
            (None, _, _) => Stands::Nothing,
            (Some(object), Some(ours), None) if object == ours => Stands::BranchOverDeletion,
            (Some(object), Some(ours), Some(_)) if object == ours => Stands::Branch,
            (Some(object), None, Some(theirs)) if object == theirs => Stands::TaskOverDeletion,
            (Some(object), Some(_), Some(theirs)) if object == theirs => Stands::Task,
            (Some(_), _, _) => Stands::Marked,
        };
        Conflicted { path, stands }
    };
    Ok(sides.into_iter().map(of).collect())
}

/// Returns the references that [`merge_again`] kept for `task` after those of
/// its `runs` that still have one, and the paths their commits changed that
/// the commits `onto..landed`, with which the Task landed, do not.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list them.
pub fn left_out(
    main: &Path,
    task: &TaskKey,
    runs: &[RunKey],
    (onto, landed): (&str, &str),
) -> Result<(Vec<String>, BTreeSet<Vec<u8>>), GitError> {
    let changed = |range: &str| -> Result<BTreeSet<Vec<u8>>, GitError> {
        let args = ["diff", "--name-only", "--no-renames", "-z", range, "--"];
        let output = closed::closed(main, &args, run::CALL_LIMIT)?;
        if !output.status.success() {
            return Err(run::failed(&args, &run::decoded(&output)));
        }
        let names = output.stdout.split(|byte| *byte == 0);
        Ok(names
            .filter(|name| !name.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    };
    let (mut kept, mut paths) = (Vec::new(), BTreeSet::new());
    for run in runs {
        let (own, base) = (kept_ref(task, run), format!("{ONTO_REFS}{task}/{run}"));
        let stands = |name: &str| repo::branch_commit(main, name, run::CALL_LIMIT);
        if stands(&own)?.is_some() && stands(&base)?.is_some() {
            paths.extend(changed(&format!("{base}...{own}"))?);
            kept.push(own);
        }
    }
    if !paths.is_empty() {
        let landed = changed(&format!("{onto}..{landed}"))?;
        paths.retain(|path| !landed.contains(path));
    }
    Ok((kept, paths))
}

/// Starts the work of `task`, whose commits up to `tip`, the work of its Run
/// `run`, conflict with `branch`, over from the head of that branch:
/// [`kept_ref`] keeps `tip`, the Task branch goes to that head, and the
/// worktree `path` holds the merge of both as changes that are not committed,
/// with conflict markers where git could write them.
///
/// A file git does not track stays, or goes to the folder that
/// [`kept_folder`] names when the merge has another one at its place. `gone`
/// says that no process of an earlier Run is left, so a git lock in the
/// worktree guards nothing and is removed.
///
/// `seen` is what [`strays`] found, which the caller has kept. When the
/// worktree holds anything else by now, none of its files is replaced and its
/// branch does not move, so the caller can look again.
///
/// A repeat of a stopped call, [`strays`] first, ends the same way. No Run may
/// be at work in the worktree.
///
/// Returns the files that went to that folder, by their paths there.
///
/// # Errors
///
/// Returns [`WorktreeError::NoCommit`] when `branch` is gone,
/// [`WorktreeError::Held`] when a git lock of a Run stands in the worktree and
/// may be in use, [`WorktreeError::Edited`] when the worktree is not as in
/// `seen`, [`WorktreeError::Write`] when a file cannot be kept,
/// [`WorktreeError::Git`] when a git call fails, and the refusals of
/// [`ensure`]. The reference stands then or `tip` is still on the Task branch.
pub fn merge_again(
    main: &Path,
    path: &Path,
    (task, run): (&TaskKey, &RunKey),
    tip: &str,
    branch: &str,
    seen: &Strays,
    gone: bool,
) -> Result<Vec<PathBuf>, WorktreeError> {
    let call = |dir: &Path, args: &[&str]| {
        let output = run::decoded(&closed::closed(dir, args, run::CALL_LIMIT)?);
        run::success(args, output)
    };
    let onto = repo::branch_commit(main, &format!("{HEADS}{branch}"), run::CALL_LIMIT)?
        .ok_or_else(|| WorktreeError::NoCommit {
            base: branch.to_owned(),
        })?;
    let (tree, _held) = unused(main, path, task, gone)?;
    let is_as = |stopped: Option<&Stopped>, changed: &[u8], staged: &[u8]| {
        let found = look(&tree, stopped)?;
        if (&*found.0, &*found.1, &*found.2) == (&*seen.head, changed, staged) {
            return Ok(());
        }
        Err(WorktreeError::Edited {
            path: path.to_path_buf(),
        })
    };
    let mut stopped = Stopped::read(main, (task, run), tip)?;
    let (mut changed, mut staged) = (&*seen.changed, &*seen.staged);
    keep(main, &kept_ref(task, run), tip, &onto)?;
    let (files, _) = merged(main, &onto, tip)?;
    // The reference below is all that tells the files of a stopped merge from
    // those of the operator, so they go before it names another commit.
    let mut kept = Vec::new();
    if stopped.as_ref().is_some_and(|stopped| stopped.onto != onto) {
        // A refusal is to move no file, and while files are moved another one
        // can be saved.
        is_as(stopped.as_ref(), changed, staged)?;
        kept = keep_untracked(main, path, run, &seen.head)?;
        is_as(stopped.as_ref(), changed, staged)?;
        call(path, &["read-tree", "--reset", "-u", &seen.head])?;
        (stopped, changed, staged) = (None, &[], &[]);
    }
    // It stays on the branch, which needs nothing of the worktree.
    keep(main, &format!("{ONTO_REFS}{task}/{run}"), &onto, &onto)?;
    kept.extend(keep_untracked(main, path, run, &files)?);
    is_as(stopped.as_ref(), changed, staged)?;
    call(path, &["read-tree", "--reset", "-u", &files])?;
    let own = format!("{HEADS}{}", tree.branch);
    let moves = ["update-ref", "--no-deref", &own, &onto, &seen.head];
    call(path, &moves)?;
    call(path, &["read-tree", &onto])?;
    Ok(kept)
}

/// The folder beside the worktree `path` that gets the files git does not
/// track and for which the merge after the Run `run` has no place.
#[must_use]
pub fn kept_folder(path: &Path, run: &RunKey) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".kept");
    path.with_file_name(name).join(run.as_str())
}

/// Moves each file of the worktree `path` that git does not track, an ignored
/// one included, and that the tree or commit `files` would overwrite, to
/// [`kept_folder`]. One with the content of the tree stays.
///
/// Returns where they are now.
///
/// # Errors
///
/// As [`merge_again`].
fn keep_untracked(
    main: &Path,
    path: &Path,
    run: &RunKey,
    files: &str,
) -> Result<Vec<PathBuf>, WorktreeError> {
    let args = ["ls-files", "--others", "-z"];
    let listed = closed::closed(path, &args, run::CALL_LIMIT)?;
    if !listed.status.success() {
        return Err(run::failed(&args, &run::decoded(&listed)).into());
    }
    let objects = objects(main, files)?;
    let mut kept = Vec::new();
    for name in listed.stdout.split(|byte| *byte == 0) {
        // A repository inside the worktree is listed as its folder.
        let name = name.strip_suffix(b"/").unwrap_or(name);
        if name.is_empty() {
            continue;
        }
        let below = [name, b"/"].concat();
        let is_folder = objects
            .range(below.clone()..)
            .next()
            .is_some_and(|(path, _)| path.starts_with(&below));
        let mut above = name.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        let is_in_file = above.any(|(end, _)| objects.contains_key(&name[..end]));
        let file = path.join(closed::os_name(name));
        let is_other = match objects.get(name) {
            Some(object) => !is_object(path, &file, object)?,
            None => false,
        };
        if !(is_folder || is_in_file || is_other) {
            continue;
        }
        let mut place = kept_folder(path, run).join(closed::os_name(name));
        // A call that was stopped may have kept one of this name.
        while fs::symlink_metadata(&place).is_ok() {
            place.as_mut_os_string().push("~");
        }
        let moved = place
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::rename(&file, &place));
        moved.map_err(|error| WorktreeError::Write {
            file: place.clone(),
            detail: error.to_string(),
        })?;
        kept.push(place);
    }
    Ok(kept)
}

/// Whether the regular file `file` of the worktree `root` has the content of
/// the blob `object`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot read it.
fn is_object(root: &Path, file: &Path, object: &str) -> Result<bool, GitError> {
    if !fs::symlink_metadata(file).is_ok_and(|found| found.is_file()) {
        return Ok(false);
    }
    let args: [&OsStr; 4] = [
        "hash-object".as_ref(),
        "--no-filters".as_ref(),
        "--".as_ref(),
        file.as_os_str(),
    ];
    let output = closed::closed(root, &args, run::CALL_LIMIT)?;
    let found = String::from_utf8_lossy(&output.stdout);
    Ok(output.status.success() && found.trim() == object)
}

/// Returns whether a commit that is in `head` and not in `base` was made for
/// `task`, as a trailer of it says. A worker may write the same words above the
/// trailers. Both are commits of the repository of `main`.
///
/// # Errors
///
/// Returns [`GitError`] when git cannot list them.
pub fn has_own_commit(
    main: &Path,
    task: &TaskKey,
    (base, head): (&str, &str),
) -> Result<bool, GitError> {
    let range = format!("{base}..{head}");
    let format = "--format=%(trailers:key=Task,valueonly,only)";
    let args = ["rev-list", "--no-commit-header", format, &range];
    let output = closed::closed(main, &args, run::CALL_LIMIT)?;
    if !output.status.success() {
        return Err(run::failed(&args, &run::decoded(&output)));
    }
    let mut tasks = output.stdout.split(|byte| *byte == b'\n');
    Ok(tasks.any(|one| one == task.as_str().as_bytes()))
}

/// Returns those of the `changed` files of the worktree `root`, each from its
/// root, that still hold a conflict marker which [`merge_again`] wrote when it
/// merged `tip` into `onto`. Git names the whole id of the commit in each, so
/// the marker of another merge, which a file may hold for good, is none.
///
/// # Errors
///
/// Returns why a file cannot be read.
pub fn marked(
    root: &Path,
    changed: &[Vec<u8>],
    (onto, tip): (&str, &str),
) -> io::Result<Vec<Vec<u8>>> {
    let (ours, theirs) = (format!(" {onto}"), format!(" {tip}"));
    let is_marker = |line: &[u8]| {
        [(b'<', &ours), (b'>', &theirs)].iter().any(|(sign, name)| {
            let signs = line.iter().take_while(|byte| *byte == sign).count();
            signs > 0 && line[signs..].starts_with(name.as_bytes())
        })
    };
    let mut found = Vec::new();
    for name in changed {
        let path = root.join(closed::os_name(name));
        // A worker may leave a link to any file, or a pipe.
        match fs::symlink_metadata(&path) {
            Ok(file) if file.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => continue,
            Err(error) => return Err(error),
        }
        if fs::read(&path)?.split(|byte| *byte == b'\n').any(is_marker) {
            found.push(name.clone());
        }
    }
    Ok(found)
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

    use eawf_model::keys::{RunKey, TaskKey};

    use super::Repo;
    use super::{
        LOCKED, Stands, Strays, TaskWorktree, WorktreeError, conflicted, ensure, has_own_commit,
        kept_ref, left_out, make_audit, merge_again, remove_audit, remove_left_audit, stray_refs,
        strays, task_branch, verify_pointers,
    };
    #[cfg(unix)]
    use super::{ensure_within, linked};

    type TestResult = Result<(), Box<dyn Error>>;

    /// [`merge_again`] after the look that goes before it.
    fn merge(
        main: &Path,
        path: &Path,
        of: (&TaskKey, &RunKey),
        tip: &str,
        branch: &str,
        gone: bool,
    ) -> Result<Vec<PathBuf>, WorktreeError> {
        let seen = strays(main, path, of, tip, gone)?;
        merge_again(main, path, of, tip, branch, &seen, gone)
    }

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

    /// The branch of the worktree [`audited`] makes.
    const AUDIT_BRANCH: &str = "feature/abc-audit-bat-0001";

    /// A repository whose branch `feature/abc` has two commits.
    struct Audited {
        _root: tempfile::TempDir,
        main: PathBuf,
        path: PathBuf,
        /// The first commit and the head.
        commits: [String; 2],
    }

    impl Audited {
        fn make(&self) -> Result<TaskWorktree, WorktreeError> {
            make_audit(&self.main, &self.path, "feature/abc", &self.commits[1])
        }

        /// Returns the commit the branch of the audit is at, if there is one.
        fn branch(&self) -> Result<Option<String>, super::GitError> {
            let name = format!("refs/heads/{AUDIT_BRANCH}");
            super::repo::branch_commit(&self.main, &name, super::run::CALL_LIMIT)
        }

        /// Asserts that neither the folder, the branch nor the entry of the
        /// worktree is there.
        fn assert_gone(&self) -> TestResult {
            assert!(!self.path.exists());
            assert_eq!(self.branch()?, None);
            assert_eq!(super::linked_entries(&self.main).count(), 0);
            Ok(())
        }
    }

    fn head(dir: &Path) -> Result<String, Box<dyn Error>> {
        Ok(super::answer(dir, &["rev-parse", "HEAD"])?.ok_or("no head")?)
    }

    fn audited() -> Result<Audited, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        fs::write(main.join(".gitignore"), "target/\n")?;
        git(&main, &["add", ".gitignore"])?;
        let first = head(&main)?;
        git(&main, &["commit", "--quiet", "-m", "two"])?;
        Ok(Audited {
            path: main.join("trees").join("audit-bat-0001"),
            commits: [first, head(&main)?],
            _root: root,
            main,
        })
    }

    #[test]
    fn audit_worktree_is_made_at_its_commit_and_removed_with_its_branch() -> TestResult {
        let on = audited()?;
        let commit = &on.commits[0];
        let tree = make_audit(&on.main, &on.path, "feature/abc", commit)?;

        assert_eq!(tree.branch, AUDIT_BRANCH);
        assert_eq!(head(&on.path)?, *commit);
        assert_eq!(on.branch()?.as_deref(), Some(commit.as_str()));
        assert!(!on.path.join(".gitignore").exists());
        assert!(!tree.git_dir.join(LOCKED).exists());
        verify_pointers(&tree, &on.main)?;

        remove_audit(&on.main, &tree, commit)?;
        on.assert_gone()
    }

    /// A Task of the repository finds no trace of an audit's worktree.
    #[test]
    fn audit_worktree_stands_in_no_tasks_way() -> TestResult {
        let on = audited()?;
        let tree = on.make()?;
        let task = ensure(
            &on.main,
            &on.main.join("trees").join("abc-0001"),
            &"ABC-0001".parse()?,
        )?;
        assert_eq!(task.branch, "feature/abc-abc-0001");
        remove_audit(&on.main, &tree, &on.commits[1])?;
        verify_pointers(&task, &on.main)?;
        assert_eq!(super::recorded_tasks(&on.main)?.len(), 1);
        Ok(())
    }

    #[test]
    fn audit_worktree_runs_no_filter_and_no_hook_of_the_repository() -> TestResult {
        let on = audited()?;
        fs::write(on.main.join(".gitattributes"), "file filter=mark\n")?;
        git(&on.main, &["add", ".gitattributes"])?;
        git(&on.main, &["commit", "--quiet", "-m", "attributes"])?;
        git(&on.main, &["config", "filter.mark.smudge", "echo ran"])?;
        let ran = on.main.join("hook-ran");
        for name in ["post-checkout", "reference-transaction"] {
            let hook = on.main.join(".git").join("hooks").join(name);
            fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
            fs::write(
                &hook,
                format!("#!/bin/sh\necho ran > '{}'\n", ran.display()),
            )?;
            #[cfg(unix)]
            fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        }
        let commit = head(&on.main)?;

        let tree = make_audit(&on.main, &on.path, "feature/abc", &commit)?;
        assert_eq!(fs::read_to_string(tree.path.join("file"))?, "one\n");
        remove_audit(&on.main, &tree, &commit)?;

        assert!(!ran.exists());
        on.assert_gone()
    }

    /// The Milestone moved on since, so the next audit has another commit.
    #[test]
    fn audit_worktree_of_an_audit_that_did_not_end_is_made_anew() -> TestResult {
        let on = audited()?;
        let old = make_audit(&on.main, &on.path, "feature/abc", &on.commits[0])?;
        fs::create_dir(old.path.join("target"))?;
        let tree = on.make()?;
        assert_eq!(head(&on.path)?, on.commits[1]);
        assert!(tree.path.join(".gitignore").is_file());
        // The operator removed the folder by hand.
        fs::remove_dir_all(&on.path)?;
        let tree = on.make()?;
        remove_audit(&on.main, &tree, &on.commits[1])?;
        on.assert_gone()
    }

    /// git or a removal was stopped before its end, which the lock tells.
    #[test]
    fn audit_worktree_that_was_half_made_or_half_removed_is_made_anew() -> TestResult {
        let on = audited()?;
        let lock = |tree: &TaskWorktree| {
            let reason = "eawf is making the worktree of audit-bat-0001";
            fs::write(tree.git_dir.join(LOCKED), reason)
        };
        // Before any file is checked out.
        let tree = on.make()?;
        lock(&tree)?;
        fs::remove_file(tree.path.join("file"))?;
        // With its branch gone and some of its files.
        let tree = on.make()?;
        assert!(tree.path.join("file").is_file());
        lock(&tree)?;
        let name = format!("refs/heads/{AUDIT_BRANCH}");
        git(&on.main, &["update-ref", "-d", &name])?;
        fs::remove_file(tree.path.join("file"))?;
        // With nothing but the lock.
        let tree = on.make()?;
        lock(&tree)?;
        fs::remove_dir_all(&tree.path)?;
        for file in fs::read_dir(&tree.git_dir)? {
            let file = file?.path();
            if file.is_dir() {
                fs::remove_dir_all(file)?;
            } else if !file.ends_with(LOCKED) {
                fs::remove_file(file)?;
            }
        }
        let tree = on.make()?;
        assert_eq!(head(&on.path)?, on.commits[1]);
        remove_audit(&on.main, &tree, &on.commits[1])?;
        on.assert_gone()
    }

    fn in_the_way(on: &Audited, names: &str) {
        let refused = on.make();
        assert!(
            matches!(&refused, Err(WorktreeError::InTheWay { what }) if what.contains(names)),
            "{refused:?}"
        );
    }

    #[test]
    fn audit_worktree_never_takes_a_branch_of_the_owner() -> TestResult {
        let on = audited()?;
        git(&on.main, &["branch", AUDIT_BRANCH])?;
        in_the_way(&on, AUDIT_BRANCH);
        assert_eq!(on.branch()?.as_deref(), Some(on.commits[1].as_str()));
        assert!(!on.path.exists());
        // Checked out in a worktree of the owner elsewhere.
        let elsewhere = on.main.join("elsewhere");
        let named = elsewhere.to_str().ok_or("no text")?;
        git(
            &on.main,
            &["worktree", "add", "--quiet", named, AUDIT_BRANCH],
        )?;
        in_the_way(&on, AUDIT_BRANCH);
        assert!(elsewhere.join("file").is_file());
        Ok(())
    }

    #[test]
    fn audit_worktree_half_made_keeps_a_branch_that_is_checked_out_elsewhere() -> TestResult {
        let on = audited()?;
        let tree = on.make()?;
        let reason = "eawf is making the worktree of audit-bat-0001";
        fs::write(tree.git_dir.join(LOCKED), reason)?;
        let elsewhere = on.main.join("elsewhere");
        let named = elsewhere.to_str().ok_or("no text")?;
        let add = ["worktree", "add", "--quiet", "--force", named, AUDIT_BRANCH];
        git(&on.main, &add)?;

        in_the_way(&on, AUDIT_BRANCH);

        assert_eq!(on.branch()?.as_deref(), Some(on.commits[1].as_str()));
        assert!(elsewhere.join("file").is_file());
        Ok(())
    }

    #[test]
    fn audit_worktree_never_takes_a_folder_of_the_owner() -> TestResult {
        let on = audited()?;
        let named = on.path.to_str().ok_or("no text")?;
        fs::create_dir_all(&on.path)?;
        fs::write(on.path.join("note"), "kept\n")?;
        in_the_way(&on, "audit-bat-0001");
        assert!(on.path.join("note").is_file());
        fs::remove_dir_all(&on.path)?;
        // A worktree on another branch, and on none.
        git(
            &on.main,
            &["worktree", "add", "--quiet", "-b", "own", named],
        )?;
        in_the_way(&on, "audit-bat-0001");
        git(&on.path, &["checkout", "--quiet", "--detach"])?;
        in_the_way(&on, "audit-bat-0001");
        assert!(on.path.join("file").is_file());
        assert_eq!(on.branch()?, None);
        Ok(())
    }

    /// A commit no audit makes is in no history of the Milestone branch.
    #[test]
    fn audit_worktree_with_a_commit_of_its_own_stays() -> TestResult {
        let on = audited()?;
        let tree = on.make()?;
        git(
            &on.path,
            &["commit", "--quiet", "--allow-empty", "-m", "own"],
        )?;
        let own = head(&on.path)?;
        in_the_way(&on, AUDIT_BRANCH);
        let refused = remove_audit(&on.main, &tree, &on.commits[1]);
        assert!(
            matches!(&refused, Err(WorktreeError::Changed { .. })),
            "{refused:?}"
        );
        assert_eq!(on.branch()?, Some(own));
        assert!(on.path.join("file").is_file());
        Ok(())
    }

    #[test]
    fn audit_worktree_with_a_change_is_neither_removed_nor_made_anew() -> TestResult {
        /// A file, what changes it in the worktree and what undoes that.
        type Change = (
            &'static str,
            fn(&Path) -> std::io::Result<()>,
            fn(&Path) -> TestResult,
        );

        let on = audited()?;
        let tree = on.make()?;
        let changes: [Change; 3] = [
            (
                "file",
                |path| fs::write(path.join("file"), "changed\n"),
                |path| git(path, &["checkout", "--quiet", "--", "file"]),
            ),
            (
                "file",
                |path| fs::remove_file(path.join("file")),
                |path| git(path, &["checkout", "--quiet", "--", "file"]),
            ),
            (
                "new",
                |path| fs::write(path.join("new"), ""),
                |path| Ok(fs::remove_file(path.join("new"))?),
            ),
        ];
        for (name, change, undo) in changes {
            change(&on.path)?;
            let refused = [
                remove_audit(&on.main, &tree, &on.commits[1]).err(),
                on.make().err(),
            ];
            for refused in refused {
                assert!(
                    matches!(&refused, Some(WorktreeError::Changed { found, .. }) if found.contains(name)),
                    "{refused:?}"
                );
            }
            assert!(on.branch()?.is_some() && on.path.join(".gitignore").is_file());
            undo(&on.path)?;
        }
        remove_audit(&on.main, &tree, &on.commits[1])?;
        on.assert_gone()
    }

    #[test]
    fn a_left_audit_worktree_goes_with_what_its_gates_changed() -> TestResult {
        let on = audited()?;
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        on.make()?;
        fs::write(on.path.join("file"), "changed\n")?;
        fs::write(on.path.join("new"), "")?;
        assert!(matches!(on.make(), Err(WorktreeError::Changed { .. })));
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        on.assert_gone()?;
        on.make()?;
        Ok(())
    }

    #[test]
    fn only_the_hubs_own_audit_worktree_is_removed_as_left() -> TestResult {
        let on = audited()?;
        let named = on.path.to_str().ok_or("no text")?;
        fs::create_dir_all(&on.path)?;
        fs::write(on.path.join("note"), "kept\n")?;
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        assert!(on.path.join("note").is_file());
        fs::remove_dir_all(&on.path)?;
        git(
            &on.main,
            &["worktree", "add", "--quiet", "-b", "own", named],
        )?;
        fs::write(on.path.join("note"), "kept\n")?;
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        assert!(on.path.join("note").is_file());
        // The branch of an audit that is there does not make it one.
        git(&on.main, &["branch", AUDIT_BRANCH])?;
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        assert!(on.path.join("note").is_file());
        assert!(on.branch()?.is_some());
        Ok(())
    }

    #[test]
    fn a_left_audit_worktree_made_in_part_is_for_the_next_audit() -> TestResult {
        let on = audited()?;
        let tree = on.make()?;
        fs::write(
            tree.git_dir.join(LOCKED),
            super::audit_reason("audit-bat-0001"),
        )?;
        remove_left_audit(&on.main, &on.path, "feature/abc")?;
        assert!(on.path.join("file").is_file());
        on.make()?;
        Ok(())
    }

    #[test]
    fn a_left_audit_worktree_with_a_commit_of_its_own_stays() -> TestResult {
        let on = audited()?;
        on.make()?;
        git(
            &on.path,
            &["commit", "--quiet", "--allow-empty", "-m", "own"],
        )?;
        let refused = remove_left_audit(&on.main, &on.path, "feature/abc");
        assert!(
            matches!(refused, Err(WorktreeError::InTheWay { .. })),
            "{refused:?}"
        );
        assert!(on.path.join("file").is_file());
        Ok(())
    }

    fn said(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        Ok(crate::run::checked(dir, args)?.trim().to_owned())
    }

    #[test]
    fn work_in_conflict_starts_over_from_the_branch_and_is_kept() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let path = main.join("trees").join("abc-0001");
        let tree = ensure(&main, &path, &task)?;
        fs::write(path.join("file"), "theirs\n")?;
        fs::write(path.join("new"), "new\n")?;
        git(&path, &["add", "--all"])?;
        git(&path, &["commit", "--quiet", "-m", "work"])?;
        let tip = said(&path, &["rev-parse", "HEAD"])?;
        fs::write(path.join("note"), "left\n")?;
        fs::write(main.join("file"), "ours\n")?;
        git(&main, &["commit", "--quiet", "--all", "-m", "other"])?;
        let onto = said(&main, &["rev-parse", "HEAD"])?;

        // The second call finds what a stopped one left.
        for _ in 0..2 {
            let moved = merge(&main, &path, (&task, &run), &tip, "feature/abc", false)?;
            assert!(moved.is_empty(), "{moved:?}");
            let kept = said(
                &main,
                &["rev-parse", "refs/eawf/kept/ABC-0001/RUN-00000001"],
            )?;
            assert_eq!(kept, tip);
            let own = format!("refs/heads/{}", tree.branch);
            assert_eq!(said(&path, &["rev-parse", &own])?, onto);
            assert_eq!(said(&path, &["rev-parse", "HEAD"])?, onto);
            let merged = fs::read_to_string(path.join("file"))?;
            for part in ["<<<<<<<", "ours\n", "=======", "theirs\n", ">>>>>>>"] {
                assert!(merged.contains(part), "{part}: {merged}");
            }
            assert_eq!(fs::read_to_string(path.join("new"))?, "new\n");
            assert_eq!(fs::read_to_string(path.join("note"))?, "left\n");
            let changed = said(&path, &["diff", "--name-only", "HEAD"])?;
            assert_eq!(changed, "file");
            let untracked = said(&path, &["ls-files", "--others"])?;
            assert_eq!(untracked, "new\nnote");
        }

        // A marker counts while one is left, and only one of this merge.
        let files: Vec<Vec<u8>> = ["file", "new", "gone", "link", "other"]
            .map(|name| name.as_bytes().to_vec())
            .into();
        fs::write(main.join("outside"), format!(">>>>>>> {tip}\n"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(main.join("outside"), path.join("link"))?;
        fs::write(
            path.join("other"),
            format!("<<<<<<< HEAD\n=======\n>>>>>>> {onto}\n {tip}\n"),
        )?;
        let marked = || super::marked(&path, &files, (&onto, &tip));
        assert_eq!(marked()?, [b"file"]);
        for (text, is_marked) in [
            (format!("a\n<<<<<<< {onto}\n"), true),
            (format!("a\r\n>>>>>>> {tip}\r\n"), true),
            (format!(">>>>>>> {tip}:before\n"), true),
            (format!("see >>>>>>> {tip}\n"), false),
            ("ours and theirs\n".to_owned(), false),
        ] {
            fs::write(path.join("file"), &text)?;
            assert_eq!(marked()?.is_empty(), !is_marked, "{text}");
        }
        Ok(())
    }

    #[test]
    fn what_a_merge_has_no_marker_for_says_which_version_stands() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let names = ["both", "binary", "dropped", "lost"];
        for name in names {
            fs::write(main.join(name), format!("{name}\n"))?;
        }
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "base"])?;
        let path = main.join("trees").join("abc-0001");
        ensure(&main, &path, &task)?;
        let change = |root: &Path, side: &str, deleted: &str, changed: &str| -> TestResult {
            fs::write(root.join("both"), format!("{side}\n"))?;
            fs::write(root.join("binary"), format!("{side}\0"))?;
            fs::write(root.join(changed), format!("{side}\n"))?;
            fs::remove_file(root.join(deleted))?;
            git(
                root,
                &["add", "--all", "--", "both", "binary", "dropped", "lost"],
            )?;
            git(root, &["commit", "--quiet", "-m", side])
        };
        change(&path, "task", "dropped", "lost")?;
        change(&main, "branch", "lost", "dropped")?;
        // The Task never touched this one.
        fs::write(main.join("of-branch"), "")?;
        git(&main, &["add", "of-branch"])?;
        git(&main, &["commit", "--quiet", "-m", "more"])?;
        let tip = said(&path, &["rev-parse", "HEAD"])?;
        assert_eq!(conflicted(&main, &task, &run)?, []);

        merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;

        let found: Vec<(Vec<u8>, Stands)> = conflicted(&main, &task, &run)?
            .into_iter()
            .map(|one| (one.path, one.stands))
            .collect();
        let expected = [
            ("binary", Stands::Branch),
            ("both", Stands::Marked),
            ("dropped", Stands::BranchOverDeletion),
            ("lost", Stands::TaskOverDeletion),
        ];
        assert_eq!(found, expected.map(|(name, stands)| (name.into(), stands)));
        assert_eq!(fs::read(path.join("binary"))?, b"branch\0");
        assert_eq!(fs::read(path.join("dropped"))?, b"branch\n");
        assert_eq!(fs::read(path.join("lost"))?, b"task\n");

        // The Task lands with one of them alone.
        let onto = said(&path, &["rev-parse", "HEAD"])?;
        fs::write(path.join("both"), "both sides\n")?;
        fs::remove_file(path.join("lost"))?;
        git(&path, &["commit", "--quiet", "--all", "-m", "again"])?;
        let sha = said(&path, &["rev-parse", "HEAD"])?;
        let runs = [run.clone(), "RUN-00000002".parse()?];
        let (kept, paths) = left_out(&main, &task, &runs, (&onto, &sha))?;
        assert_eq!(kept, [kept_ref(&task, &run)]);
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            [&b"binary"[..], b"dropped", b"lost"]
        );
        Ok(())
    }

    /// The branch tracks what the Task had git ignore, or a file where the
    /// Task has a folder.
    #[test]
    fn a_merge_overwrites_no_file_git_does_not_track() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        fs::write(main.join(".gitignore"), "*.out\n")?;
        git(&main, &["add", ".gitignore"])?;
        git(&main, &["commit", "--quiet", "-m", "base"])?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let path = main.join("trees").join("abc-0001");
        ensure(&main, &path, &task)?;
        fs::write(path.join("file"), "task\n")?;
        git(&path, &["commit", "--quiet", "--all", "-m", "work"])?;
        let tip = said(&path, &["rev-parse", "HEAD"])?;
        fs::create_dir(main.join("as-file.out"))?;
        fs::create_dir(path.join("as-folder"))?;
        fs::write(path.join("a.out"), "mine\n")?;
        fs::write(path.join("same.out"), "same\n")?;
        fs::write(path.join("free.out"), "free\n")?;
        fs::write(path.join("as-file.out"), "a file\n")?;
        fs::write(path.join("as-folder/b.out"), "in a folder\n")?;
        fs::write(main.join("file"), "branch\n")?;
        fs::write(main.join("a.out"), "theirs\n")?;
        fs::write(main.join("same.out"), "same\n")?;
        fs::write(main.join("as-file.out/c"), "theirs\n")?;
        fs::write(main.join("as-folder"), "theirs\n")?;
        let names = ["a.out", "same.out", "as-file.out/c", "as-folder"];
        git(&main, &[&["add", "--force", "--"][..], &names].concat())?;
        git(&main, &["commit", "--quiet", "--all", "-m", "branch"])?;
        // A call that was stopped had kept one of the same name.
        let kept = path.with_file_name("abc-0001.kept").join("RUN-00000001");
        fs::create_dir_all(&kept)?;
        fs::write(kept.join("a.out"), "earlier\n")?;

        let moved = merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;
        let again = merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;

        let places = ["a.out~", "as-file.out", "as-folder/b.out"];
        assert_eq!(moved, places.map(|name| kept.join(name)));
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(fs::read_to_string(kept.join("a.out"))?, "earlier\n");
        assert_eq!(fs::read_to_string(kept.join("a.out~"))?, "mine\n");
        assert_eq!(fs::read_to_string(kept.join("as-file.out"))?, "a file\n");
        let inner = fs::read_to_string(kept.join("as-folder/b.out"))?;
        assert_eq!(inner, "in a folder\n");
        assert_eq!(fs::read_to_string(path.join("free.out"))?, "free\n");
        for name in names {
            let (ours, theirs) = (fs::read(path.join(name))?, fs::read(main.join(name))?);
            assert_eq!(ours, theirs, "{name}");
        }
        Ok(())
    }

    #[test]
    fn only_a_commit_of_the_task_itself_is_its_own() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        let task: TaskKey = "ABC-0001".parse()?;
        let base = said(&main, &["rev-parse", "HEAD"])?;
        let commit = |text: &str| -> TestResult {
            git(&main, &["commit", "--quiet", "--allow-empty", "-m", text])
        };
        let has = |base: &str| has_own_commit(&main, &task, (base, "HEAD"));
        commit("other\n\nBatch: BAT-0001\nTask: ABC-00010\nSee: ABC-0001")?;
        commit("about\n\nsee Task: ABC-0001")?;
        commit(
            "Task: ABC-0001\n\nin the title\n\nTask: ABC-0001\n\nBatch: BAT-0001\nTask: ABC-0002",
        )?;
        assert!(!has(&base)?);
        commit("own\n\nBatch: BAT-0001\nTask: ABC-0001")?;
        commit("of the operator, on top")?;
        assert!(has(&base)?);
        assert!(!has("HEAD~1")?);
        Ok(())
    }

    #[test]
    fn work_in_conflict_stays_as_it_is_without_a_branch_or_beside_a_lock() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = plain_root(&root)?.join("main");
        repository(&main, "feature/abc")?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let path = main.join("trees").join("abc-0001");
        let tree = ensure(&main, &path, &task)?;
        let tip = said(&path, &["rev-parse", "HEAD"])?;
        fs::write(path.join("file"), "changed\n")?;
        let gone = merge(&main, &path, (&task, &run), &tip, "gone", true);
        assert!(
            matches!(&gone, Err(WorktreeError::NoCommit { base }) if base == "gone"),
            "{gone:?}"
        );
        fs::write(tree.git_dir.join("index.lock"), "")?;
        let again = |gone| merge(&main, &path, (&task, &run), &tip, "feature/abc", gone);
        let held = again(false);
        assert!(matches!(&held, Err(WorktreeError::Held { .. })), "{held:?}");
        assert_eq!(fs::read_to_string(path.join("file"))?, "changed\n");
        // The machine that held it went down.
        again(true)?;
        assert!(!tree.git_dir.join("index.lock").exists());
        Ok(())
    }

    /// A Task in `root` whose committed work conflicts with the branch in
    /// `file`, and the commit of it.
    fn in_conflict(root: &tempfile::TempDir) -> Result<(PathBuf, PathBuf, String), Box<dyn Error>> {
        let main = plain_root(root)?.join("main");
        repository(&main, "feature/abc")?;
        fs::write(main.join("more"), "base\n")?;
        fs::write(main.join("other"), "base\n")?;
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "base"])?;
        let path = main.join("trees").join("abc-0001");
        ensure(&main, &path, &"ABC-0001".parse()?)?;
        fs::write(path.join("file"), "task\n")?;
        fs::write(path.join("new"), "new\n")?;
        git(&path, &["add", "--all"])?;
        git(&path, &["commit", "--quiet", "-m", "work"])?;
        let tip = said(&path, &["rev-parse", "HEAD"])?;
        fs::write(main.join("file"), "branch\n")?;
        git(&main, &["commit", "--quiet", "--all", "-m", "branch"])?;
        Ok((main, path, tip))
    }

    #[test]
    fn a_look_finds_what_the_operator_did_in_any_form() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let look = || strays(&main, &path, (&task, &run), &tip, true);
        let none = Strays {
            head: tip.clone(),
            kept: None,
            changed: Vec::new(),
            staged: Vec::new(),
        };
        assert_eq!(look()?, none);
        assert!(stray_refs(&main, &task)?.is_empty());

        // Git passes over the one that is marked; another one is staged and
        // then written again, one is new and one is gone.
        git(&path, &["update-index", "--assume-unchanged", "more"])?;
        fs::write(path.join("more"), "marked\n")?;
        fs::write(path.join("file"), "staged\n")?;
        fs::write(path.join("added"), "added\n")?;
        git(&path, &["add", "file", "added"])?;
        fs::write(path.join("file"), "written\n")?;
        fs::remove_file(path.join("other"))?;
        let found = look()?;
        assert_eq!((&found.head, &found.kept), (&tip, &None));
        let (changed, staged) = (
            String::from_utf8(found.changed.clone())?,
            String::from_utf8(found.staged.clone())?,
        );
        for part in ["+marked\n", "+written\n", "+added\n", "-base\n"] {
            assert!(changed.contains(part), "{part}: {changed}");
        }
        assert!(!changed.contains("staged"), "{changed}");
        assert!(staged.contains("+staged\n"), "{staged}");
        assert!(!staged.contains("added"), "{staged}");

        // Changed once more, it is not what was looked at.
        fs::write(path.join("file"), "later\n")?;
        let again = |seen: &Strays| {
            merge_again(&main, &path, (&task, &run), &tip, "feature/abc", seen, true)
        };
        let refused = again(&found);
        assert!(
            matches!(&refused, Err(WorktreeError::Edited { .. })),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(path.join("file"))?, "later\n");
        assert_eq!(said(&path, &["rev-parse", "HEAD"])?, tip);

        git(&path, &["commit", "--quiet", "--all", "-m", "resolved"])?;
        let own = said(&path, &["rev-parse", "HEAD"])?;
        let refused = again(&none);
        assert!(
            matches!(&refused, Err(WorktreeError::Edited { .. })),
            "{refused:?}"
        );
        assert_eq!(said(&path, &["rev-parse", "HEAD"])?, own);
        let found = look()?;
        let kept = format!("refs/eawf/kept/ABC-0001-{own}");
        let expected = Strays {
            head: own.clone(),
            kept: Some(kept.clone()),
            ..none
        };
        assert_eq!(found, expected);
        again(&found)?;
        assert_eq!(said(&main, &["rev-parse", &kept])?, own);
        assert_eq!(stray_refs(&main, &task)?, [kept]);
        assert_eq!(stray_refs(&main, &"ABC-0002".parse()?)?, [""; 0]);
        Ok(())
    }

    /// Git leaves the three versions of a path in the index until someone
    /// says which one it is.
    #[test]
    fn a_look_finds_a_resolution_in_the_middle_of_a_merge() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        assert!(git(&path, &["merge", "--quiet", "feature/abc"]).is_err());
        fs::write(path.join("file"), "both\n")?;
        let seen = strays(&main, &path, (&task, &run), &tip, true)?;
        assert!(String::from_utf8(seen.changed.clone())?.contains("+both\n"));
        assert!(seen.staged.is_empty());
        merge_again(
            &main,
            &path,
            (&task, &run),
            &tip,
            "feature/abc",
            &seen,
            true,
        )?;
        assert!(fs::read_to_string(path.join("file"))?.contains("<<<<<<<"));
        Ok(())
    }

    /// Wherever the first call stopped, and also when the branch moved on
    /// since, what the hub wrote is not taken for work, and what the operator
    /// wrote over it is.
    #[test]
    fn a_stopped_merge_leaves_nothing_that_looks_like_work() -> TestResult {
        // The references, the files, the branch and the index.
        for stop in 0..=4 {
            for moves in [false, true] {
                for edits in [false, true] {
                    let case = format!("{stop} {moves} {edits}");
                    let root = tempfile::tempdir()?;
                    let (main, path, tip) = in_conflict(&root)?;
                    let (task, run): (TaskKey, RunKey) =
                        ("ABC-0001".parse()?, "RUN-00000001".parse()?);
                    let of = (&task, &run);
                    merge(&main, &path, of, &tip, "feature/abc", true)?;
                    let onto = said(&main, &["rev-parse", "HEAD"])?;
                    let files = super::merged(&main, &onto, &tip)?.0;
                    let branch = said(&path, &["symbolic-ref", "HEAD"])?;
                    if stop < 4 {
                        git(&path, &["read-tree", "--reset", "-u", &files])?;
                    }
                    if stop < 3 {
                        git(&path, &["update-ref", "--no-deref", &branch, &tip])?;
                    }
                    if stop < 2 {
                        git(&path, &["read-tree", "--reset", "-u", &tip])?;
                    }
                    if stop < 1 {
                        git(
                            &main,
                            &["update-ref", "-d", "refs/eawf/onto/ABC-0001/RUN-00000001"],
                        )?;
                    }
                    if moves {
                        fs::write(main.join("file"), "branch again\n")?;
                        git(&main, &["commit", "--quiet", "--all", "-m", "moved"])?;
                    }
                    if edits {
                        fs::write(path.join("file"), "both\n")?;
                    }

                    let seen = strays(&main, &path, of, &tip, true)?;
                    let changed = String::from_utf8(seen.changed.clone())?;
                    assert_eq!(seen.kept, None, "{case}");
                    assert!(seen.staged.is_empty(), "{case}");
                    assert_eq!(changed.contains("+both\n"), edits, "{case}: {changed}");
                    assert_eq!(changed.is_empty(), !edits, "{case}: {changed}");
                    merge_again(&main, &path, of, &tip, "feature/abc", &seen, true)?;
                    let text = fs::read_to_string(path.join("file"))?;
                    let (ours, head) = if moves {
                        ("\nbranch again\n", said(&main, &["rev-parse", "HEAD"])?)
                    } else {
                        ("\nbranch\n", onto)
                    };
                    for part in ["<<<<<<<", ours, "task\n"] {
                        assert!(text.contains(part), "{case}: {text}");
                    }
                    assert_eq!(said(&path, &["rev-parse", "HEAD"])?, head, "{case}");
                    assert!(stray_refs(&main, &task)?.is_empty(), "{case}");
                    assert!(!path.with_file_name("abc-0001.kept").exists(), "{case}");
                }
            }
        }
        Ok(())
    }

    /// The second call stops once it has named the commit the branch moved to, as
    /// a file it is to keep has no place to go.
    #[test]
    fn a_merge_that_stopped_twice_leaves_nothing_that_looks_like_work() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;
        fs::write(main.join("file"), "branch again\n")?;
        fs::write(main.join("added"), "of the branch\n")?;
        git(&main, &["add", "file", "added"])?;
        git(&main, &["commit", "--quiet", "-m", "moved"])?;
        fs::write(path.join("added"), "of the worktree\n")?;
        let kept = path.with_file_name("abc-0001.kept");
        fs::write(&kept, "")?;
        let stopped = merge(&main, &path, (&task, &run), &tip, "feature/abc", true);
        assert!(
            matches!(&stopped, Err(WorktreeError::Write { .. })),
            "{stopped:?}"
        );
        let onto = "refs/eawf/onto/ABC-0001/RUN-00000001";
        let head = said(&main, &["rev-parse", "HEAD"])?;
        assert_eq!(said(&main, &["rev-parse", onto])?, head);
        fs::remove_file(&kept)?;
        let seen = strays(&main, &path, (&task, &run), &tip, true)?;
        assert!(seen.kept.is_none() && seen.changed.is_empty(), "{seen:?}");
        merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;
        let text = fs::read_to_string(path.join("file"))?;
        assert!(text.contains("\nbranch again\n"), "{text}");
        Ok(())
    }

    #[test]
    fn a_merge_after_the_branch_moved_replaces_no_edit_made_since_the_look() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let of = (&task, &run);
        merge(&main, &path, of, &tip, "feature/abc", true)?;
        let onto = said(&path, &["rev-parse", "HEAD"])?;
        fs::write(main.join("file"), "branch again\n")?;
        git(&main, &["commit", "--quiet", "--all", "-m", "moved"])?;
        git(&path, &["rm", "--quiet", "--cached", "more"])?;
        fs::write(path.join("more"), "mine\n")?;
        let seen = strays(&main, &path, of, &tip, true)?;
        fs::write(path.join("other"), "later\n")?;

        let refused = merge_again(&main, &path, of, &tip, "feature/abc", &seen, true);

        assert!(
            matches!(&refused, Err(WorktreeError::Edited { .. })),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(path.join("other"))?, "later\n");
        assert_eq!(said(&path, &["rev-parse", "HEAD"])?, onto);
        // A refused merge moves no file aside.
        assert_eq!(fs::read_to_string(path.join("more"))?, "mine\n");
        Ok(())
    }

    /// One git call is given a part of them only.
    #[test]
    fn a_look_has_every_one_of_many_changed_files_in_its_patch() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        let count = 2 * super::PATHS_PER_CALL + 1;
        for number in 0..count {
            fs::write(path.join(format!("many-{number}")), format!("{number}\n"))?;
        }
        git(&path, &["add", "--all"])?;

        let seen = strays(&main, &path, (&task, &run), &tip, true)?;

        let changed = String::from_utf8(seen.changed)?;
        for number in 0..count {
            let file = format!("+++ b/many-{number}\n");
            assert!(changed.contains(&file), "{number}");
        }
        Ok(())
    }

    /// No test sees a sync, but one that cannot be made is refused.
    #[cfg(unix)]
    #[test]
    fn a_commit_is_kept_only_with_what_it_is_made_of_on_the_disk() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        fs::write(path.join("other"), "of the operator\n")?;
        git(&path, &["commit", "--quiet", "--all", "-m", "mine"])?;
        let object = said(&path, &["rev-parse", "HEAD:other"])?;
        let (folder, name) = object.split_at(2);
        let object = main.join(".git/objects").join(folder).join(name);
        let allow = |mode| fs::set_permissions(&object, fs::Permissions::from_mode(mode));
        let look = || strays(&main, &path, (&task, &run), &tip, true);

        allow(0o000)?;
        let refused = look();
        assert!(
            matches!(&refused, Err(WorktreeError::Write { file, .. }) if *file == object),
            "{refused:?}"
        );
        assert!(stray_refs(&main, &task)?.is_empty());

        allow(0o444)?;
        look()?;
        assert_eq!(stray_refs(&main, &task)?.len(), 1);
        Ok(())
    }

    /// The files of an earlier merge go before the next one is made, and with
    /// them what has no place in the commit of the worktree.
    #[test]
    fn a_merge_after_the_branch_moved_overwrites_no_file_git_does_not_track() -> TestResult {
        let root = tempfile::tempdir()?;
        let (main, path, tip) = in_conflict(&root)?;
        let (task, run): (TaskKey, RunKey) = ("ABC-0001".parse()?, "RUN-00000001".parse()?);
        merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;
        fs::write(main.join("file"), "branch again\n")?;
        git(&main, &["commit", "--quiet", "--all", "-m", "moved"])?;
        fs::remove_file(path.join("other"))?;
        fs::create_dir(path.join("other"))?;
        fs::write(path.join("other/under"), "in a folder\n")?;
        git(&path, &["rm", "--quiet", "--cached", "more"])?;
        fs::write(path.join("more"), "mine\n")?;

        let moved = merge(&main, &path, (&task, &run), &tip, "feature/abc", true)?;

        let kept = path.with_file_name("abc-0001.kept").join("RUN-00000001");
        assert_eq!(moved, ["more", "other/under"].map(|name| kept.join(name)));
        assert_eq!(fs::read_to_string(kept.join("more"))?, "mine\n");
        let under = fs::read_to_string(kept.join("other/under"))?;
        assert_eq!(under, "in a folder\n");
        assert_eq!(fs::read_to_string(path.join("more"))?, "base\n");
        assert_eq!(fs::read_to_string(path.join("other"))?, "base\n");
        Ok(())
    }

    #[test]
    fn audit_worktree_at_no_commit_leaves_nothing() -> TestResult {
        let on = audited()?;
        let failed = make_audit(&on.main, &on.path, "feature/abc", &"1".repeat(40));
        assert!(matches!(&failed, Err(WorktreeError::Git(_))), "{failed:?}");
        on.assert_gone()
    }
}
