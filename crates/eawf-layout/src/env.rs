//! A read-only view of environment variables.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

/// The environment variables a path resolver reads, held as a value.
///
/// Resolvers take this view instead of reading the process environment so
/// that every system's table can be checked on any host without changing
/// the process environment, which edition 2024 allows only inside an
/// unchecked block, and that is confined to eawf-platform.
#[derive(Debug, Clone, Default)]
pub struct Env(BTreeMap<OsString, OsString>);

impl Env {
    /// Captures the environment of the current process.
    #[must_use]
    pub fn from_process() -> Self {
        std::env::vars_os().collect()
    }

    /// Returns the value of `name`, or `None` when it is unset or empty.
    ///
    /// An empty value counts as unset, as the XDG base directory
    /// specification asks, so `VAR=` never yields a root at the filesystem
    /// root or the working directory.
    pub(crate) fn get(&self, name: &str) -> Option<&OsStr> {
        self.0
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|value| !value.is_empty())
    }
}

impl<K: Into<OsString>, V: Into<OsString>> FromIterator<(K, V)> for Env {
    /// Builds a view holding exactly `pairs`; a later pair of the same name
    /// replaces an earlier one.
    fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }
}
