//! The append log with group commit, the seal and decision files, the cache
//! database and the importer. The only crate that writes under a state home.

pub mod bench;
pub mod blob;
pub mod committed;
pub mod doctor;
pub mod error;
pub mod format;
pub mod import;
mod lock;
pub mod log;
pub mod record;
mod recovery;
pub mod registry;
pub mod relpath;
pub mod writer;

/// Re-exported so the crates above the store take their `.ea` paths from
/// eawf-layout without a dependency of their own on it.
pub use eawf_layout::Repo;
