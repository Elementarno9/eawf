//! `release-manifest.json`: the record the gate's `dist` job writes for one
//! gated commit, which the release attaches and the preflight reads back.

use serde::{Deserialize, Serialize};

use crate::version::{Channel, ReleaseVersion};

/// The schema of a release manifest. The value is the format's only version
/// marker, so any other value is refused rather than read as a newer format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManifestSchema {
    /// `eawf.release-manifest/1`.
    #[serde(rename = "eawf.release-manifest/1")]
    V1,
}

/// The fields of a release manifest, exactly as the JSON file holds them.
///
/// A value of this type may be inconsistent; [`ReleaseManifest::new`] checks
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFields {
    /// The schema marker.
    pub schema: ManifestSchema,
    /// The repository as `owner/name`.
    pub repository: String,
    /// The version in the tree at `sha`.
    pub version: ReleaseVersion,
    /// The channel; it must be the one `version` implies.
    pub channel: Channel,
    /// The gated commit, 40 lowercase hex digits.
    pub sha: String,
    /// The tree of the gated commit, 40 lowercase hex digits.
    pub tree: String,
    /// The Milestone key of the seal file at `sha`, or null when the tree
    /// holds none. The key must be present even when null.
    #[serde(deserialize_with = "Option::deserialize")]
    pub milestone: Option<String>,
    /// `sha256:` and the digest of the seal file's bytes, or null when the
    /// tree holds no seal file. The key must be present even when null.
    #[serde(deserialize_with = "Option::deserialize")]
    pub seal_sha256: Option<String>,
    /// The gate run that tested `sha` and built the artefacts.
    pub gate: GateRun,
    /// Every file the gate built.
    pub artefacts: Vec<Artefact>,
    /// Every npm package tarball the gate built.
    pub npm: Vec<NpmPackage>,
}

/// The GitHub Actions run of the gate workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateRun {
    /// The workflow file name, for example `gate.yaml`.
    pub workflow: String,
    /// The GitHub Actions run id.
    pub run_id: u64,
    /// The attempt number of that run, counted from 1.
    pub run_attempt: u32,
}

/// One built file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artefact {
    /// The file name.
    pub name: String,
    /// The platform triple the file is for, or `npm` for an npm tarball.
    pub target: String,
    /// The file size in bytes.
    pub bytes: u64,
    /// The SHA-256 digest of the file.
    pub sha256: String,
}

/// One npm package tarball.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpmPackage {
    /// The package name, for example `@elementarno/eawf`.
    pub name: String,
    /// The package version.
    pub version: ReleaseVersion,
    /// The tarball file name.
    pub tarball: String,
    /// The npm integrity string of the tarball (sha512).
    pub integrity: String,
}

/// A release manifest whose fields agree with each other.
///
/// It serialises as its fields; it is read only through
/// [`ReleaseManifest::from_json`] or built through [`ReleaseManifest::new`],
/// so every value of this type has passed the checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ReleaseManifest(ManifestFields);

impl ReleaseManifest {
    /// Checks the fields of a manifest.
    ///
    /// # Errors
    ///
    /// - [`ManifestError::ChannelMismatch`] when `channel` is not the one
    ///   `version` implies.
    /// - [`ManifestError::ObjectIdInvalid`] when `sha` or `tree` is not 40
    ///   lowercase hex digits.
    pub fn new(fields: ManifestFields) -> Result<Self, ManifestError> {
        let implied = fields.version.channel();
        if fields.channel != implied {
            return Err(ManifestError::ChannelMismatch {
                version: fields.version.to_string(),
                channel: fields.channel,
                implied,
            });
        }
        for (field, value) in [("sha", &fields.sha), ("tree", &fields.tree)] {
            if !is_object_id(value) {
                return Err(ManifestError::ObjectIdInvalid {
                    field,
                    value: value.clone(),
                });
            }
        }
        Ok(Self(fields))
    }

    /// Reads a manifest from the text of `release-manifest.json`.
    ///
    /// # Errors
    ///
    /// - [`ManifestError::Json`] when the text is not JSON of the manifest
    ///   shape: a missing or unknown field, a wrong type, an unknown schema or
    ///   channel, or an invalid version.
    /// - Every error of [`ReleaseManifest::new`].
    pub fn from_json(text: &str) -> Result<Self, ManifestError> {
        Self::new(serde_json::from_str(text)?)
    }

    /// The checked fields.
    #[must_use]
    pub fn fields(&self) -> &ManifestFields {
        &self.0
    }
}

/// A git object id as the manifest records it: full length, lowercase.
fn is_object_id(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A release manifest that cannot be read or whose fields disagree.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The text is not JSON of the manifest shape.
    #[error("manifest_invalid: {0}")]
    Json(#[from] serde_json::Error),
    /// The channel is not the one the version implies.
    #[error(
        "manifest_channel_mismatch: version {version} is {implied}, the manifest says {channel}"
    )]
    ChannelMismatch {
        /// The manifest's version.
        version: String,
        /// The manifest's channel.
        channel: Channel,
        /// The channel the version implies.
        implied: Channel,
    },
    /// `sha` or `tree` is not 40 lowercase hex digits.
    #[error("manifest_object_id_invalid: {field} is {value:?}, expected 40 lowercase hex digits")]
    ObjectIdInvalid {
        /// The field name, `sha` or `tree`.
        field: &'static str,
        /// The value as given.
        value: String,
    },
}
