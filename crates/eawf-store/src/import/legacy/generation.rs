//! The generation a 0.7.4 tree reads from: the opt-in declaration, the
//! epoch marker and `selected.json`, checked against each other.

use std::path::{Path, PathBuf};

use eawf_layout::Repo;
use serde::Deserialize;

use super::error::LegacyError;
use super::lines::read_document;
use crate::import::native;

/// The hex digits of the manifest digest a generation id carries after
/// `gen-`, as 0.7.4 names its generations.
const GENERATION_ID_HEX: usize = 16;

/// The length of a sha256 digest in hex digits.
const SHA256_HEX: usize = 64;

/// The opt-in declaration, relative to the main checkout.
#[must_use]
pub fn opt_in_path() -> PathBuf {
    native(Repo::LEGACY_OPT_IN_REL)
}

/// The epoch marker, relative to the main checkout.
#[must_use]
pub fn marker_path() -> PathBuf {
    generations_dir().join("EPOCH2_ACTIVE.json")
}

/// The selection pointer, relative to the main checkout.
#[must_use]
pub fn selection_path() -> PathBuf {
    generations_dir().join("selected.json")
}

fn generations_dir() -> PathBuf {
    native(Repo::GENERATIONS_DIR_REL)
}

/// `.ea/epoch2-opt-in.json`: the declaration that opted the repository into
/// epoch 2, with the backup taken before its cutover.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptIn {
    pub backup_digest: String,
    pub backup_ts: String,
    pub declared_by: String,
    pub opt_in: bool,
    pub purpose: String,
}

/// `.ea/generations/EPOCH2_ACTIVE.json`: the marker naming the generation
/// readers are in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    pub epoch: u8,
    /// The digest of the generation's bytes at activation; later native
    /// writes change those bytes, so it is kept and never recomputed.
    pub generation_digest: String,
    pub generation_id: String,
    pub manifest_digest: String,
    pub schema_version: String,
    pub written_at: String,
}

/// `.ea/generations/selected.json`: the pointer naming the generation the
/// tree reads from.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub approval_digest: String,
    pub generation_id: String,
    pub manifest_digest: String,
    pub placement_digest: String,
    pub schema_version: String,
    pub selected_at: String,
}

/// The resolved generation of a 0.7.4 tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    /// The generation id, such as `gen-ca819f3245bf71a8`; it keys the
    /// import's journal rows and receipt element.
    pub id: String,
    /// The generation's folder, relative to the main checkout.
    pub dir: PathBuf,
    pub opt_in: OptIn,
    pub marker: Marker,
    pub selection: Selection,
}

/// Resolves the generation of the 0.7.4 tree at `root` from its marker and
/// `selected.json`.
///
/// `selected.json` is verified by its manifest digest: a 64-digit hex
/// digest whose first 16 digits follow `gen-` in the generation id, equal
/// to the digest the marker pins.
///
/// # Errors
///
/// [`LegacyError::Missing`], [`LegacyError::Io`] or
/// [`LegacyError::Document`] for an absent or malformed declaration, marker
/// or selection; [`LegacyError::GenerationMismatch`] when the marker names
/// another generation than the selection; [`LegacyError::SelectedDigest`]
/// when the selection's digest fails the check above.
pub(super) fn resolve(root: &Path) -> Result<Generation, LegacyError> {
    let opt_in: OptIn = read_document(root, opt_in_path())?;
    let marker: Marker = read_document(root, marker_path())?;
    let selection: Selection = read_document(root, selection_path())?;
    if marker.generation_id != selection.generation_id {
        return Err(LegacyError::GenerationMismatch {
            marker: marker.generation_id,
            selected: selection.generation_id,
        });
    }
    let digest = &selection.manifest_digest;
    let addressed = digest.len() == SHA256_HEX
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && selection.generation_id == format!("gen-{}", &digest[..GENERATION_ID_HEX]);
    if !addressed || marker.manifest_digest != *digest {
        return Err(LegacyError::SelectedDigest {
            generation: selection.generation_id,
            digest: selection.manifest_digest,
            pinned: marker.manifest_digest,
        });
    }
    Ok(Generation {
        id: selection.generation_id.clone(),
        dir: generations_dir().join(&selection.generation_id),
        opt_in,
        marker,
        selection,
    })
}
