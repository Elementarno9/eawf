//! The exclusive writer lock of a repository's store.
//!
//! The lock is an operating-system file lock (`flock` on Unix, `LockFileEx`
//! on Windows) on the runtime file `writer.lock`. It dies with the process
//! that holds it, so the file is never removed and a crashed writer leaves
//! nothing to clean up.

use std::fs::{File, TryLockError};

use eawf_layout::{Repo, RuntimeFile, private_file_options};

use crate::error::StoreError;

/// The held writer lock; dropping it releases the lock and keeps the file.
#[derive(Debug)]
pub(crate) struct WriterLock {
    _file: File,
}

impl WriterLock {
    /// Takes the exclusive writer lock of `repo` without waiting, creating
    /// the lock file when it is absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::LockHeld`] when another open file, in this
    /// process or another, holds the lock, and [`StoreError::Io`] when the
    /// lock file cannot be made, opened or locked.
    pub(crate) fn take(repo: &Repo) -> Result<Self, StoreError> {
        let path = repo
            .runtime_file(RuntimeFile::WriterLock)
            .map_err(|e| StoreError::io(&repo.main_root, &e))?;
        let file = private_file_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| StoreError::io(&path, &e))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(StoreError::LockHeld { path }),
            Err(TryLockError::Error(e)) => Err(StoreError::io(&path, &e)),
        }
    }
}
