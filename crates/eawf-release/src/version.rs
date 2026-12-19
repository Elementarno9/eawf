//! The release version grammar and the channel it implies.
//!
//! A release is a pure function of the landed commit, so the channel, the npm
//! dist-tag and the GitHub pre-release flag are all derived from the version
//! text and never configured separately.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A release version: a SemVer 2.0.0 version as the workspace `Cargo.toml`
/// publishes it, for example `0.1.0-dev.1` or `0.1.0`.
///
/// It serialises as its text and refuses invalid text on deserialisation, so a
/// version read from any wire record is already checked.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ReleaseVersion(semver::Version);

impl ReleaseVersion {
    /// The channel the version belongs to: `prerelease` when the version has a
    /// pre-release part, else `stable`. Build metadata plays no part.
    #[must_use]
    pub fn channel(&self) -> Channel {
        if self.0.pre.is_empty() {
            Channel::Stable
        } else {
            Channel::Prerelease
        }
    }
}

impl FromStr for ReleaseVersion {
    type Err = VersionError;

    /// Parses `text` as a SemVer version with all three numbers.
    ///
    /// # Errors
    ///
    /// [`VersionError::Invalid`] when `text` is not SemVer, which includes a
    /// leading `v` and a missing minor or patch number.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        semver::Version::parse(text)
            .map(Self)
            .map_err(|source| VersionError::Invalid {
                text: text.to_owned(),
                source,
            })
    }
}

impl TryFrom<String> for ReleaseVersion {
    type Error = VersionError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<ReleaseVersion> for String {
    fn from(version: ReleaseVersion) -> Self {
        version.to_string()
    }
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The release channel of a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// A version with a pre-release part, such as `0.1.0-dev.1`.
    Prerelease,
    /// A version without a pre-release part, such as `0.1.0`.
    Stable,
}

impl Channel {
    /// The npm dist-tag a version of this channel is published under: `next`
    /// for `prerelease`, `latest` for `stable`.
    #[must_use]
    pub fn npm_dist_tag(self) -> &'static str {
        match self {
            Self::Prerelease => "next",
            Self::Stable => "latest",
        }
    }

    /// Whether the GitHub Release is flagged pre-release; a `stable` release
    /// is marked latest instead.
    #[must_use]
    pub fn is_github_prerelease(self) -> bool {
        match self {
            Self::Prerelease => true,
            Self::Stable => false,
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Prerelease => "prerelease",
            Self::Stable => "stable",
        })
    }
}

/// A version text that is not a release version.
#[derive(Debug, thiserror::Error)]
pub enum VersionError {
    /// The text is not SemVer.
    #[error("version_invalid: {text}")]
    Invalid {
        /// The text as given.
        text: String,
        /// The SemVer parser's reason.
        #[source]
        source: semver::Error,
    },
}
