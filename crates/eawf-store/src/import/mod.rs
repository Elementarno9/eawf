//! `eawf import`: converts an eawf 0.7.4 tree into the store's layout.

pub mod config;
pub mod convert;
pub mod git;
pub mod journal;
pub mod legacy;
pub mod receipt;
pub mod registry;
pub mod run;
pub mod scrub;
pub mod shadow;
pub mod worktrees;

pub use run::{ImportError, Options, Outcome, run};

use std::path::PathBuf;

/// Returns the layout path `rel`, written with `/` separators, as a path
/// joined with the platform's separator, so paths shown on Windows keep
/// one separator; a trailing `/` is dropped.
pub(crate) fn native(rel: &str) -> PathBuf {
    rel.split('/').filter(|part| !part.is_empty()).collect()
}

/// Returns the layout folder path `rel` without its trailing `/`, as git
/// pathspecs and labels name it.
pub(crate) fn bare(rel: &str) -> &str {
    rel.trim_end_matches('/')
}
