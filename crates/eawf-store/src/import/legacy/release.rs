//! The release stores under `.ea/store/`, read through frozen legacy
//! structs. Their rows are never rewritten: the importer extracts the last
//! release from them, and git history keeps the files.

use std::path::{Path, PathBuf};

use eawf_layout::Repo;
use serde::Deserialize;
use serde_json::Value;

use super::error::LegacyError;
use super::lines::{Counted, Source, count_rows, read_rows};
use crate::import::native;

/// One line of a 0.7.4 store file: the envelope every store shares around
/// a payload of the store's kind.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreRow<P> {
    pub artifact_ids: Value,
    pub blob_refs: Value,
    pub created_at: String,
    pub id: String,
    pub kind: String,
    pub payload: P,
    pub schema_version: String,
    pub scope_id: String,
    pub summary: String,
    pub updated_at: Option<String>,
}

/// The five release stores, each absent in a tree that never released, and
/// the event store, which is counted only: the importer converts none of
/// it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseStores {
    pub record: Option<Source<StoreRow<ReleaseRecordV07>>>,
    pub checkpoint_receipt: Option<Source<StoreRow<CheckpointReceipt>>>,
    pub release: Option<Source<StoreRow<ReleaseOperation>>>,
    pub conformance_stage: Option<Source<StoreRow<ConformanceStage>>>,
    pub train_advance: Option<Source<StoreRow<TrainAdvance>>>,
    pub event: Option<Counted>,
}

/// Reads the release stores and counts the event store of the tree at
/// `root`, the main checkout.
///
/// # Errors
///
/// [`LegacyError::Row`] for the first refused line and [`LegacyError::Io`]
/// for an unreadable file.
pub(super) fn read_releases(root: &Path) -> Result<ReleaseStores, LegacyError> {
    Ok(ReleaseStores {
        record: read_store(root, "release_record")?,
        checkpoint_receipt: read_store(root, "release_checkpoint_receipt")?,
        release: read_store(root, "release")?,
        conformance_stage: read_store(root, "conformance_stage")?,
        train_advance: read_store(root, "release_train_advance")?,
        event: present(root, store_path("event"))
            .map(|rel| count_rows(root, rel))
            .transpose()?,
    })
}

/// The store file `name`, relative to the main checkout.
pub(super) fn store_path(name: &str) -> PathBuf {
    native(Repo::LEGACY_STORE_DIR_REL).join(format!("{name}.jsonl"))
}

fn read_store<P: for<'de> Deserialize<'de>>(
    root: &Path,
    name: &str,
) -> Result<Option<Source<StoreRow<P>>>, LegacyError> {
    present(root, store_path(name))
        .map(|rel| read_rows(root, rel))
        .transpose()
}

fn present(root: &Path, rel: PathBuf) -> Option<PathBuf> {
    root.join(&rel).is_file().then_some(rel)
}

/// One line of `release_record.jsonl`, frozen as 0.7.4 wrote it. The importer
/// reads it and never writes one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRecordV07 {
    pub adoption: Option<Value>,
    pub approval_ref: Option<String>,
    pub approved_inputs: Option<Value>,
    /// The authority epoch the record was written under; read and never
    /// carried into a new row.
    pub authority_epoch: Option<u8>,
    pub channel: String,
    pub key: String,
    pub last_invalidation: Option<Value>,
    pub manifest_digest: Option<String>,
    pub manifest_ref: Option<String>,
    pub membership_refs: Vec<String>,
    pub policy_revision: u64,
    pub publication_operation_ref: Option<String>,
    pub revision: u64,
    pub schema_version: String,
    pub source_sha: Option<String>,
    pub source_tree_sha: Option<String>,
    pub status: String,
    pub supersedes_release_ref: Option<String>,
    pub target_statuses: Value,
    pub uid: String,
    pub version: String,
}

/// One line of `release_checkpoint_receipt.jsonl`. `gate` stays a plain string,
/// so retired gate names read like any other.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointReceipt {
    pub expires_at: String,
    pub gate: String,
    pub issued_at: String,
    pub manifest_digest: String,
    pub receipt_ref: String,
    pub release_key: String,
    pub source_sha: String,
}

/// One line of `release.jsonl`: a release operation.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseOperation {
    pub idempotency_key: String,
    pub kind: String,
    pub opened_at: String,
    pub operation_id: String,
    pub proof_digest: String,
    pub publication_receipts: Value,
    pub release_ref: String,
    pub request_fingerprint: String,
    pub revision: u64,
    pub schema_version: String,
    pub status: String,
}

/// One line of `conformance_stage.jsonl`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConformanceStage {
    pub completed_at: String,
    pub evidence_ref: String,
    pub outcome: String,
    pub reason_code: Option<String>,
    pub stage: String,
    pub started_at: String,
}

/// One line of `release_train_advance.jsonl`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainAdvance {
    pub advanced_at: String,
    pub closed_key: String,
    pub closed_revision: u64,
    pub opened_key: String,
    pub receipt_refs: Vec<String>,
    pub train_id: String,
    pub train_revision: u64,
}
