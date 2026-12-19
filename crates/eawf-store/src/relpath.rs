//! The repository-relative path a log record cites.

use eawf_model::rows::{RepoPath, RepoPathError};
use serde::{Deserialize, Serialize};

/// A [`RepoPath`] that also holds no NUL. A log line is JSON, which can
/// carry `\u0000` inside a string, and no file name on any system holds
/// one, so such a path could never name the file it cites.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelPath(RepoPath);

/// A string refused as a [`RelPath`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RelPathError {
    /// The string holds a NUL.
    #[error("{0:?} is not a repository-relative path: it holds a NUL")]
    Nul(String),
    /// The string breaks a rule of [`RepoPath`]: it is empty, absolute,
    /// starts with a drive, holds a backslash or a `..` segment.
    #[error(transparent)]
    Repo(#[from] RepoPathError),
}

impl RelPath {
    /// Returns the path as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl TryFrom<String> for RelPath {
    type Error = RelPathError;

    /// Accepts `value` when it is a [`RepoPath`] without a NUL.
    ///
    /// # Errors
    ///
    /// Returns [`RelPathError::Nul`] when `value` holds a NUL, otherwise
    /// [`RelPathError::Repo`] naming the first [`RepoPath`] rule it breaks.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.contains('\0') {
            return Err(RelPathError::Nul(value));
        }
        Ok(Self(RepoPath::try_from(value)?))
    }
}

impl From<RelPath> for String {
    fn from(path: RelPath) -> Self {
        path.0.into()
    }
}
