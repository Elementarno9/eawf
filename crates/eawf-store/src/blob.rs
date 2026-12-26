//! The content-addressed store of `state` bodies over the record cap.

use std::fs;
use std::io::Write as _;
use std::path::Path;

use eawf_layout::private_file_options;
use eawf_model::keys::Digest;
use eawf_model::rows::BlobRef;

use crate::error::StoreError;
use crate::log::sha256_hex;
use crate::record::Kind;

/// Stores `body` as `<dir>/<first two hex>/<sha256 hex>` and returns its
/// reference. A blob already present is kept as it is: its name is its
/// digest, so it holds the same bytes.
///
/// `dir` is the blobs folder; `kind` is the kind of the record the body
/// belongs to, named by an encoding refusal.
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the blob cannot be written and synced.
pub(crate) fn write(dir: &Path, kind: Kind, body: &[u8]) -> Result<BlobRef, StoreError> {
    let hex = sha256_hex(body);
    let blob = Digest::try_from(format!("sha256:{hex}")).map_err(|e| StoreError::Encode {
        kind: kind.as_str(),
        reason: e.to_string(),
    })?;
    // The shard folder sits under the private blobs folder, so the umask
    // mode it gets exposes nothing.
    let shard = dir.join(&hex[..2]);
    let path = shard.join(&hex);
    if !path.exists() {
        fs::create_dir_all(&shard).map_err(|e| StoreError::io(&shard, &e))?;
        // Written aside and renamed, so a cut-short write never leaves a
        // file under the digest's name.
        let partial = shard.join(format!("{hex}.partial"));
        let mut file = private_file_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&partial)
            .map_err(|e| StoreError::io(&partial, &e))?;
        file.write_all(body)
            .and_then(|()| file.sync_data())
            .map_err(|e| StoreError::io(&partial, &e))?;
        fs::rename(&partial, &path).map_err(|e| StoreError::io(&path, &e))?;
    }
    Ok(BlobRef {
        blob,
        bytes: body.len() as u64,
    })
}

/// Reads the body `blob` cites from the blobs folder `dir`.
///
/// # Errors
///
/// Returns [`StoreError::Io`] when the blob cannot be read, or when its
/// bytes do not hash to its digest or have another length than `blob`
/// records.
pub fn read(dir: &Path, blob: &BlobRef) -> Result<Vec<u8>, StoreError> {
    let hex = blob.blob.as_str().trim_start_matches("sha256:");
    let path = dir.join(&hex[..2]).join(hex);
    let body = fs::read(&path).map_err(|e| StoreError::io(&path, &e))?;
    if sha256_hex(&body) != hex || body.len() as u64 != blob.bytes {
        return Err(StoreError::Io {
            path,
            reason: "the blob does not hold the body its reference names".to_owned(),
        });
    }
    Ok(body)
}
