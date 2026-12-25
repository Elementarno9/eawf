//! The lock that says a git of eawf still works on a Task worktree.
//!
//! A hub that is killed leaves the git it started running, and no later hub
//! knows of it. So every call that may write in a worktree has the file
//! `<worktree>.git-lock` beside it, under a shared lock, as its standard
//! input. The system keeps the lock for as long as any process has that open
//! file: git, and what git starts that reads the same input, as the checkout
//! of `git worktree add` does. The jail of a Run shows no file beside its
//! worktree, so no Run can hold the lock.
//!
//! Not covered are a git an eawf without this lock started, a program that
//! was given another input and outlived git, as a fetch of missing objects,
//! which writes in no worktree, and a file system without file locks, on
//! which each such call fails. On Windows the git of a hub that is gone ends
//! with it, by its job object, and no call has the file.
//!
//! The hub itself takes the lock with [`hold`] where more than one call must
//! be over before anything else may work in the worktree.

use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::run::GitError;

/// How often a lock that is held is tried again.
const POLL: Duration = Duration::from_millis(20);

/// Returns the lock file of `worktree`.
fn file(worktree: &Path) -> PathBuf {
    let mut name = worktree.file_name().unwrap_or_default().to_owned();
    name.push(".git-lock");
    worktree.with_file_name(name)
}

fn refused(worktree: &Path, error: &io::Error) -> GitError {
    GitError::Spawn {
        detail: format!("cannot lock {}: {error}", file(worktree).display()),
    }
}

/// The worktrees this process holds with a [`Hold`].
static OWN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The lock of a worktree, held until this is dropped. One process has at
/// most one for a worktree.
#[derive(Debug)]
pub struct Hold {
    _lock: File,
    worktree: PathBuf,
}

impl Drop for Hold {
    fn drop(&mut self) {
        OWN.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.worktree);
    }
}

/// Whether this process has a [`Hold`] of `worktree`.
pub(crate) fn is_own(worktree: &Path) -> bool {
    OWN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(worktree)
}

/// Takes the lock file of `worktree` under a shared lock, as a git call does.
/// The missing folders above `worktree` are made. Until the [`Hold`] is
/// dropped, [`crate::worktree::ensure`] refuses the worktree.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when the file cannot be made or locked.
pub fn hold(worktree: &Path) -> Result<Hold, GitError> {
    let lock = locked(worktree).map_err(|error| refused(worktree, &error))?;
    let worktree = worktree.to_path_buf();
    OWN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(worktree.clone());
    Ok(Hold {
        _lock: lock,
        worktree,
    })
}

/// Opens the lock file of `worktree` and takes the shared lock.
///
/// # Errors
///
/// Returns the file system's error.
fn locked(worktree: &Path) -> io::Result<File> {
    if let Some(folder) = worktree.parent() {
        std::fs::create_dir_all(folder)?;
    }
    // The file is empty, so a program that reads it finds its end.
    let held = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(file(worktree))?;
    // Only `is_free` takes the other kind, and gives it up at once.
    held.lock_shared()?;
    Ok(held)
}

/// Returns the standard input of a git call that may write in `worktree`,
/// which holds the lock until the last process with it is gone.
///
/// # Errors
///
/// As [`hold`].
#[cfg(unix)]
pub(crate) fn input(worktree: &Path) -> Result<Stdio, GitError> {
    locked(worktree)
        .map(Stdio::from)
        .map_err(|error| refused(worktree, &error))
}

/// The job object of a call ends it with its hub.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the Unix function of this name can fail"
)]
pub(crate) fn input(_worktree: &Path) -> Result<Stdio, GitError> {
    Ok(Stdio::null())
}

/// Returns whether no process of an [`input`] and no [`Hold`] of `worktree`
/// is left, once that is so or `wait` has passed.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when the lock cannot be looked at.
pub(crate) fn is_free(worktree: &Path, wait: Duration) -> Result<bool, GitError> {
    let deadline = Instant::now() + wait;
    let held = match File::open(file(worktree)) {
        Ok(held) => held,
        // No call was ever made there.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(refused(worktree, &error)),
    };
    loop {
        match held.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(POLL);
            }
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(refused(worktree, &error)),
        }
    }
}
