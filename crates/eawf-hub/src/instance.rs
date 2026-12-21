//! The install record `instance.json` in the hub home, written by the
//! installer and read by the hub at boot.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_model::seal::UtcTimestamp;
use serde::Deserialize;

/// The file name of the install record in the hub home.
pub const INSTANCE_FILE: &str = "instance.json";

/// The install record of one instance.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceRecord {
    /// The instance this home belongs to.
    pub instance: String,
    /// The installed binary version, such as `0.1.0-dev.3`.
    pub version: String,
    /// The folder holding `eawf`, `eawfd` and `eawf-hook`.
    pub bin_dir: PathBuf,
    /// The store formats the installed binary reads and writes.
    pub store_format: StoreFormat,
    /// The major of the installed hub's wire protocol.
    pub protocol: u32,
    /// The last install or upgrade.
    pub installed_at: UtcTimestamp,
}

/// The store formats of an installed binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreFormat {
    /// The oldest format read.
    pub read_min: u32,
    /// The format written.
    pub write: u32,
}

/// Why `instance.json` could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The file exists but cannot be read.
    #[error("cannot read {}: {source}", path.display())]
    Io {
        /// The record's path.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
    /// The file breaks JSON or the closed model.
    #[error("{} is not an install record: {source}", path.display())]
    Parse {
        /// The record's path.
        path: PathBuf,
        /// The parser's error, naming line and column.
        source: serde_json::Error,
    },
}

impl InstanceRecord {
    /// Reads the record in `hub_home`; `None` when the home has none, as
    /// for a hub run in the foreground from a checkout.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::Io`] when the file exists but cannot be read
    /// and [`RecordError::Parse`] when it breaks the model.
    pub fn read(hub_home: &Path) -> Result<Option<Self>, RecordError> {
        let path = hub_home.join(INSTANCE_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(RecordError::Io { path, source }),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| RecordError::Parse { path, source })
    }
}
