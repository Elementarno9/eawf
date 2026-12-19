//! The release notes the release workflow's `prepare` job writes into a
//! draft GitHub Release. They are never edited after publication, so the
//! notes of a version are a pure function of its changelog section and its
//! release manifest.

use sha2::{Digest, Sha256};

use crate::manifest::{ManifestError, ReleaseManifest};
use crate::preflight::changelog_section;
use crate::version::ReleaseVersion;

/// The unsigned-binary notice. The same text is printed by `install.ps1`
/// and shown on the install page, so it is kept word for word.
pub const WINDOWS_NOTICE: &str = "E\u{e4} binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.";

/// Builds the release notes of `version`.
///
/// The notes are the body of the `## [<version>]` section of `changelog`
/// with its surrounding blank lines removed, then a `### Windows` paragraph
/// holding [`WINDOWS_NOTICE`], then the footer lines `Milestone: <key>` and
/// `Seal-SHA256: <digest>` when the manifest names them, `Gate-Run: <run
/// id>` and `Manifest: sha256:<64 hex>` of the manifest bytes as given.
///
/// # Parameters
///
/// - `changelog`: the text of `CHANGELOG.md`.
/// - `version`: the version being released.
/// - `manifest`: the bytes of `release-manifest.json`.
///
/// # Returns
///
/// The notes as markdown, ending in a newline.
///
/// # Errors
///
/// - [`NotesError::SectionMissing`] when `changelog` has no `## [<version>]`
///   heading.
/// - [`NotesError::SectionEmpty`] when the section holds only whitespace.
/// - [`NotesError::Manifest`] when `manifest` is not a valid release
///   manifest.
/// - [`NotesError::VersionMismatch`] when the manifest is of another
///   version.
pub fn build(
    changelog: &str,
    version: &ReleaseVersion,
    manifest: &[u8],
) -> Result<String, NotesError> {
    let section =
        changelog_section(changelog, version).ok_or_else(|| NotesError::SectionMissing {
            version: version.clone(),
        })?;
    let section = section.trim_start_matches(['\n', '\r']).trim_end();
    if section.trim().is_empty() {
        return Err(NotesError::SectionEmpty {
            version: version.clone(),
        });
    }
    let parsed =
        ReleaseManifest::new(serde_json::from_slice(manifest).map_err(ManifestError::from)?)?;
    let fields = parsed.fields();
    if fields.version != *version {
        return Err(NotesError::VersionMismatch {
            version: version.clone(),
            manifest: fields.version.clone(),
        });
    }

    let mut notes = format!("{section}\n\n### Windows\n\n{WINDOWS_NOTICE}\n\n");
    if let Some(milestone) = &fields.milestone {
        notes.push_str(&format!("Milestone: {milestone}\n"));
    }
    if let Some(seal) = &fields.seal_sha256 {
        notes.push_str(&format!("Seal-SHA256: {seal}\n"));
    }
    notes.push_str(&format!("Gate-Run: {}\n", fields.gate.run_id));
    let digest: String = Sha256::digest(manifest)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    notes.push_str(&format!("Manifest: sha256:{digest}\n"));
    Ok(notes)
}

/// Release notes that cannot be built.
#[derive(Debug, thiserror::Error)]
pub enum NotesError {
    /// The changelog has no section for the version.
    #[error("notes_section_missing: CHANGELOG.md has no ## [{version}] section")]
    SectionMissing {
        /// The version asked for.
        version: ReleaseVersion,
    },
    /// The changelog section of the version holds only whitespace.
    #[error("notes_section_empty: the ## [{version}] section of CHANGELOG.md is empty")]
    SectionEmpty {
        /// The version asked for.
        version: ReleaseVersion,
    },
    /// The manifest is not a valid release manifest.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// The manifest is of another version.
    #[error("notes_version_mismatch: the release manifest is of {manifest}, not {version}")]
    VersionMismatch {
        /// The version asked for.
        version: ReleaseVersion,
        /// The manifest's version.
        manifest: ReleaseVersion,
    },
}
