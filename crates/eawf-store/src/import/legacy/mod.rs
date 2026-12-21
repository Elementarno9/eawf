//! Closed readers for every eawf 0.7.4 source the importer converts.
//!
//! Each source parses into frozen legacy types that refuse an unknown field
//! and a duplicate key, naming the file and line, so a row is never dropped
//! or collapsed on its way into the new layout. Every source keeps its rows
//! in file order, so the rows read per collection equal its line count.
//! This is the only module that names the 0.7 epoch files and fields.

mod document;
mod error;
mod generation;
mod ledger;
mod lines;
mod release;
mod rewrite;
mod rows;

use std::path::PathBuf;

use eawf_layout::{Class, Repo};

pub use document::{
    CampaignRecord, Enveloped, InFlightTask, OpenQuestion, PendingAction, PlanRevision,
    PreviousProjection, ProjectName, ProjectRow, RepositoryRow, StateDocument, StateProject,
    StateTask, StatusFile, StatusHalf, StatusProjection, TrackRecord, UnboundStatus,
};
pub use error::{LegacyError, RowDefect};
pub use generation::{
    Generation, Marker, OptIn, Selection, marker_path, opt_in_path, selection_path,
};
pub use ledger::{
    ArtifactPayload, AuditPayload, BatchPayload, CalibrationPayload, DecisionPayload,
    IncidentPayload, Ledger, LedgerRow, Ledgers, LegacyLedgerPayload, MemoryPayload,
    MilestonePayload, ReceiptPayload, TaskPayload,
};
pub use lines::{Counted, Source};
pub use release::{
    CheckpointReceipt, ConformanceStage, ReleaseOperation, ReleaseRecordV07, ReleaseStores,
    StoreRow, TrainAdvance,
};
pub use rewrite::{CommitRef, RewriteMap, RewritePair};
pub use rows::{
    AcceptanceBundle, ArtifactRecord, ArtifactRevision, AuditRecord, BatchGeneration, BatchLanded,
    BatchRecord, CalibrationImport, CampaignFinding, ChangeRow, ContentArtifact, ContinuedRecord,
    DecisionRecord, EvidenceRecord, GateRun, HostCallReceipt, ImportedRecord, LandedAdoption,
    LegacyDecision, LegacyImport, LegacyIncident, MemoryNote, MigratedRecord, MilestoneReadmission,
    MilestoneRecord, ProofReceipt, SandboxDecision, SemanticReceipt, SpikeReport, StoreImport,
    TaskRecord, TaskRelease, Wrapped,
};

/// Everything the importer reads from one 0.7.4 tree.
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyTree {
    pub generation: Generation,
    /// The generation document, `state.json` in the generation's folder.
    pub document: StateDocument,
    /// The generation document's path, relative to the main checkout.
    pub document_path: PathBuf,
    /// The generation's status projection, relative to the main checkout;
    /// `None` when the tree has none. It is laid over `document`.
    pub status_path: Option<PathBuf>,
    pub project: ProjectName,
    pub ledgers: Ledgers,
    /// The committed change history, then the local one.
    pub history: Vec<Source<ChangeRow>>,
    pub releases: ReleaseStores,
    /// The rewrite pairs as read; `None` when the tree has no rewrite map.
    pub rewrite_pairs: Option<Source<RewritePair>>,
    pub rewrite_map: RewriteMap,
}

/// Reads the 0.7.4 tree of `repo`: its generation, generation document,
/// every ledger, change history and release store, and its rewrite map.
///
/// The tree is opened read-only and nothing is written. The generation's
/// local tier is read where present: its ledgers, its change history and
/// its `status.json`, which is laid over the generation document as 0.7.4
/// reads it, so a Task in flight keeps its status.
///
/// # Errors
///
/// [`LegacyError::NotLegacy`] when `repo` is not a 0.7 tree,
/// [`LegacyError::GenerationMismatch`] and [`LegacyError::SelectedDigest`]
/// when the generation does not resolve, and any other [`LegacyError`]
/// for the first source that is absent, unreadable or refused.
pub fn read_tree(repo: &Repo) -> Result<LegacyTree, LegacyError> {
    if repo.class != Class::Legacy07 {
        return Err(LegacyError::NotLegacy {
            main_root: repo.main_root.clone(),
            class: repo.class,
        });
    }
    let root = repo.main_root.as_path();
    let generation = generation::resolve(root)?;
    let document_path = generation.dir.join("state.json");
    let (mut document, digest): (StateDocument, String) =
        lines::read_document_with_digest(root, document_path.clone())?;
    let status_path = Some(generation.dir.join("local").join("status.json"))
        .filter(|rel| root.join(rel).is_file());
    if let Some(rel) = &status_path {
        let projection: StatusFile = lines::read_document(root, rel.clone())?;
        document.overlay(&projection, &digest);
    }
    let project = document.project_name(&document_path)?;
    let ledgers = ledger::read_ledgers(root, &generation.dir)?;
    let history = ledger::read_history(root, &generation.dir)?;
    let releases = release::read_releases(root)?;
    let (rewrite_pairs, rewrite_map) = rewrite::read_rewrite_map(root)?;
    Ok(LegacyTree {
        generation,
        document,
        document_path,
        status_path,
        project,
        ledgers,
        history,
        releases,
        rewrite_pairs,
        rewrite_map,
    })
}
