//! The shadow import's folders: the result is built under the hub home's
//! `scratch/`, outside `shadow/`, so no hub takes a half-built folder for a
//! shadow, and renamed into place whole once the leak gate passes.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::StoreError;

/// The three folders of one project's shadow import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowFolders {
    /// `<hub home>/scratch/shadow-<CODE>/`, where the result is built.
    pub build: PathBuf,
    /// `<hub home>/shadow/<CODE>/`, the folder a hub serves.
    pub live: PathBuf,
    /// `<hub home>/scratch/shadow-<CODE>.old/`, where the replaced folder
    /// waits for its deletion.
    pub old: PathBuf,
}

impl ShadowFolders {
    /// Names the folders of the project `code` under `hub_home`.
    #[must_use]
    pub fn new(hub_home: &Path, code: &str) -> Self {
        let scratch = hub_home.join("scratch");
        Self {
            build: scratch.join(format!("shadow-{code}")),
            live: hub_home.join("shadow").join(code),
            old: scratch.join(format!("shadow-{code}.old")),
        }
    }

    /// Replaces the live folder with the built one: the live folder is
    /// renamed aside, the built one renamed into place, and the old one
    /// deleted, so a reader sees the previous folder or the new one whole.
    /// An old folder a crashed run left is deleted first.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] when a folder cannot be made, renamed or
    /// deleted; until the second rename the live folder is as it was.
    pub fn publish(&self) -> Result<(), StoreError> {
        remove_folder(&self.old)?;
        if let Some(parent) = self.live.parent() {
            fs::create_dir_all(parent).map_err(|error| StoreError::io(parent, &error))?;
        }
        let replaced = match fs::rename(&self.live, &self.old) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(StoreError::io(&self.live, &error)),
        };
        fs::rename(&self.build, &self.live).map_err(|error| StoreError::io(&self.build, &error))?;
        if replaced {
            remove_folder(&self.old)?;
        }
        Ok(())
    }
}

/// Makes `dir` an empty folder, deleting whatever a failed run left there.
///
/// # Errors
///
/// [`StoreError::Io`] when the folder cannot be deleted or made.
pub(crate) fn fresh_folder(dir: &Path) -> Result<(), StoreError> {
    remove_folder(dir)?;
    fs::create_dir_all(dir).map_err(|error| StoreError::io(dir, &error))
}

/// Deletes `dir` and everything under it; an absent folder is no error.
///
/// # Errors
///
/// [`StoreError::Io`] when the folder cannot be deleted.
pub(crate) fn remove_folder(dir: &Path) -> Result<(), StoreError> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StoreError::io(dir, &error)),
    }
}
