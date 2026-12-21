//! Repository ownership: the `owner.json` record naming the one instance
//! that owns a repository, and the exclusive `writer.lock` beside it.
//!
//! The lock is an operating-system file lock, so it dies with the process
//! that holds it and a crashed hub leaves nothing to clean up. A hub takes
//! it before it claims a repository or hands it over, so a second hub of
//! another instance that holds it keeps the claim from going through.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::PathBuf;

use eawf_layout::{Repo, RuntimeFile, private_file_options};
use eawf_model::seal::UtcTimestamp;
use eawf_store::committed;
use eawf_store::error::StoreError;
use serde::{Deserialize, Serialize};

/// The record `<main_root>/.ea/local/runtime/owner.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerRecord {
    /// The owning instance.
    pub instance: String,
    /// The owner's hub home, where its `instance.json` is found.
    pub hub_home: PathBuf,
    /// The owner's version at claim time.
    pub version: String,
    /// The store format the owner writes.
    pub store_format: u32,
    /// The first claim or the last hand-over.
    pub claimed_at: UtcTimestamp,
}

/// What a repository's `owner.json` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// No record: nobody claimed the repository, a removal released it, or
    /// the file was deleted by hand.
    Unclaimed,
    /// A record that parses.
    Claimed(OwnerRecord),
    /// A record that fails its closed model, as a truncated write or a
    /// hand edit leaves it; the parser's message.
    Unreadable(String),
}

/// Reads the `owner.json` of `repo`.
///
/// # Errors
///
/// Returns the [`io::Error`] of a file that exists but cannot be read.
pub fn read(repo: &Repo) -> io::Result<Owner> {
    let Some(path) = existing_runtime_file(repo, RuntimeFile::Owner)? else {
        return Ok(Owner::Unclaimed);
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Owner::Unclaimed),
        Err(error) => return Err(error),
    };
    Ok(match serde_json::from_slice(&bytes) {
        Ok(record) => Owner::Claimed(record),
        Err(error) => Owner::Unreadable(error.to_string()),
    })
}

/// Writes `record` as the `owner.json` of `repo`, whole, by temporary file
/// and rename, so a reader never sees half a record.
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the folder or the file cannot be
/// written; the old record then stays.
pub fn write(repo: &Repo, record: &OwnerRecord) -> Result<(), StoreError> {
    let path = repo
        .runtime_file(RuntimeFile::Owner)
        .map_err(|error| StoreError::Io {
            path: repo.main_root.clone(),
            reason: error.to_string(),
        })?;
    let rel = path.strip_prefix(&repo.main_root).unwrap_or(&path);
    let mut bytes = serde_json::to_vec_pretty(record).map_err(|error| StoreError::Io {
        path: path.clone(),
        reason: error.to_string(),
    })?;
    bytes.push(b'\n');
    committed::write_file(repo, rel, &bytes, None)
}

/// Deletes the `owner.json` of `repo`, releasing the repository to any
/// instance; a repository with none, or whose folder is gone, needs
/// nothing.
///
/// # Errors
///
/// Returns the [`io::Error`] of a record that exists but cannot be
/// removed.
pub fn release(repo: &Repo) -> io::Result<()> {
    let Some(path) = existing_runtime_file(repo, RuntimeFile::Owner)? else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The held `writer.lock` of one repository; dropping it releases the
/// lock and keeps the file.
#[derive(Debug)]
pub struct WriterLock {
    _file: File,
}

impl WriterLock {
    /// Takes the writer lock of `repo` without waiting, creating the lock
    /// file when it is absent.
    ///
    /// Returns `None` when another open file, in this process or another,
    /// holds the lock.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a lock file that cannot be made,
    /// opened or locked.
    pub fn try_take(repo: &Repo) -> io::Result<Option<Self>> {
        let path = repo.runtime_file(RuntimeFile::WriterLock)?;
        let file = private_file_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

/// Returns the path of `file` when the runtime folder exists, and `None`
/// otherwise, so a read or a removal never creates the folder, or a gone
/// main checkout, as [`Repo::runtime_file`] would.
fn existing_runtime_file(repo: &Repo, file: RuntimeFile) -> io::Result<Option<PathBuf>> {
    if repo.main_root.join(Repo::RUNTIME_DIR_REL).is_dir() {
        repo.runtime_file(file).map(Some)
    } else {
        Ok(None)
    }
}
