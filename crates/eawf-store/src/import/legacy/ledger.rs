//! The generation's ledgers and change histories, each line read through
//! the closed shapes of its collection.
//!
//! A collection's payload is an untagged enum matched by shape, with one
//! arm per shape and an explicit legacy arm for the rows 0.7.4 carried over
//! from the 0.6 store. The Run ledger is counted, never parsed: the importer
//! archives it.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::error::LegacyError;
use super::lines::{Counted, Source, count_rows, read_rows};
use super::rows::{
    AcceptanceBundle, ArtifactRecord, ArtifactRevision, AuditRecord, BatchGeneration, BatchLanded,
    BatchRecord, CalibrationImport, CampaignFinding, ChangeRow, ContentArtifact, ContinuedRecord,
    DecisionRecord, EvidenceRecord, GateRun, HostCallReceipt, ImportedRecord, LandedAdoption,
    LegacyDecision, LegacyImport, LegacyIncident, MemoryNote, MigratedRecord, MilestoneReadmission,
    MilestoneRecord, ProofReceipt, SandboxDecision, SemanticReceipt, SpikeReport, StoreImport,
    TaskRecord, TaskRelease, Wrapped,
};

/// The folder beside a ledger that holds its sealed snapshot.
const SNAPSHOTS: &str = "snapshots";

/// The file extension of every ledger and history file.
const JSONL: &str = "jsonl";

/// The Run ledger's collection, counted and never parsed.
const RUN: &str = "run";

/// One ledger line: the envelope every collection shares around a payload
/// of its collection's shapes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerRow<P> {
    pub collection: String,
    pub payload: P,
    pub record_key: String,
    pub recorded_at: String,
    pub schema_version: String,
    pub status: String,
    /// The digest of the line this one supersedes; a legacy reference.
    pub supersedes: Option<String>,
}

/// A Task ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum TaskPayload {
    Task(TaskRecord),
    Release(TaskRelease),
    Legacy(MigratedRecord),
    LegacyContinued(ContinuedRecord),
}

/// A Batch ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum BatchPayload {
    Batch(BatchRecord),
    Generation(BatchGeneration),
    Adoption(LandedAdoption),
    Landed(BatchLanded),
    Legacy(MigratedRecord),
}

/// A Milestone ledger payload. Legacy phases, which have no `MLS-` key,
/// read through the legacy arm.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum MilestonePayload {
    Milestone(MilestoneRecord),
    AcceptanceBundle(AcceptanceBundle),
    Readmission(MilestoneReadmission),
    Legacy(MigratedRecord),
}

/// A Decision ledger payload. A legacy row's own status is `imported`; the
/// Decision's status is the one its 0.6 record carries.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum DecisionPayload {
    Decision(Wrapped<DecisionRecord>),
    Legacy(ImportedRecord<LegacyDecision>),
}

/// An incident ledger payload; 0.7.4 holds only carried-over incidents.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum IncidentPayload {
    Legacy(ImportedRecord<LegacyIncident>),
}

/// An audit ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum AuditPayload {
    Audit(Wrapped<AuditRecord>),
    Legacy(StoreImport),
}

/// An artifact ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ArtifactPayload {
    Artifact(Wrapped<ArtifactRecord>),
    Revision(ArtifactRevision),
    Content(ContentArtifact),
    SpikeReport(SpikeReport),
    Legacy(StoreImport),
}

/// A memory ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum MemoryPayload {
    Note(MemoryNote),
    Legacy(StoreImport),
}

/// An estimate or actual ledger payload; 0.7.4 holds only carried-over
/// rows.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum CalibrationPayload {
    Legacy(CalibrationImport),
}

/// A payload of the `legacy` ledger: 0.6 sessions and worktrees.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum LegacyLedgerPayload {
    Legacy(LegacyImport),
}

/// A receipt ledger payload.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ReceiptPayload {
    GateRun(GateRun),
    Proof(ProofReceipt),
    SandboxDecision(SandboxDecision),
    Semantic(SemanticReceipt),
    HostCall(HostCallReceipt),
}

/// The files of one collection in the order 0.7.4 reads them: the sealed
/// snapshot, the committed live file, then the local file.
#[derive(Debug, Clone, PartialEq)]
pub struct Ledger<P> {
    pub sources: Vec<Source<LedgerRow<P>>>,
}

impl<P> Default for Ledger<P> {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
        }
    }
}

impl<P: for<'de> Deserialize<'de>> Ledger<P> {
    fn read(&mut self, root: &Path, rel: PathBuf) -> Result<(), LegacyError> {
        self.sources.push(read_rows(root, rel)?);
        Ok(())
    }
}

/// Every ledger of a generation, one field per 0.7.4 collection.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ledgers {
    pub actual: Ledger<CalibrationPayload>,
    pub artifact: Ledger<ArtifactPayload>,
    pub audit: Ledger<AuditPayload>,
    pub batch: Ledger<BatchPayload>,
    pub campaign_finding: Ledger<CampaignFinding>,
    pub decision: Ledger<DecisionPayload>,
    pub estimate: Ledger<CalibrationPayload>,
    pub evidence: Ledger<EvidenceRecord>,
    pub incident: Ledger<IncidentPayload>,
    pub legacy: Ledger<LegacyLedgerPayload>,
    pub memory: Ledger<MemoryPayload>,
    pub milestone: Ledger<MilestonePayload>,
    pub receipt: Ledger<ReceiptPayload>,
    pub task: Ledger<TaskPayload>,
    /// The Run ledger's files with their line counts; the importer archives
    /// it instead of converting it.
    pub run: Vec<Counted>,
}

impl Ledgers {
    /// Reads the file `rel` into the collection `stem` names.
    fn read(&mut self, root: &Path, stem: &str, rel: PathBuf) -> Result<(), LegacyError> {
        match stem {
            "actual" => self.actual.read(root, rel),
            "artifact" => self.artifact.read(root, rel),
            "audit" => self.audit.read(root, rel),
            "batch" => self.batch.read(root, rel),
            "campaign_finding" => self.campaign_finding.read(root, rel),
            "decision" => self.decision.read(root, rel),
            "estimate" => self.estimate.read(root, rel),
            "evidence" => self.evidence.read(root, rel),
            "incident" => self.incident.read(root, rel),
            "legacy" => self.legacy.read(root, rel),
            "memory" => self.memory.read(root, rel),
            "milestone" => self.milestone.read(root, rel),
            "receipt" => self.receipt.read(root, rel),
            "task" => self.task.read(root, rel),
            RUN => {
                self.run.push(count_rows(root, rel)?);
                Ok(())
            }
            _ => Err(LegacyError::UnknownLedger { file: rel }),
        }
    }
}

/// Reads every ledger of the generation at `generation_dir`: the sealed
/// snapshots, the committed ledgers, then the local tier's ledgers.
///
/// `root` is the main checkout; `generation_dir` is relative to it.
///
/// # Errors
///
/// [`LegacyError::UnknownLedger`] for a file naming no 0.7.4 collection,
/// [`LegacyError::Snapshots`] for a ledger with two snapshots,
/// [`LegacyError::Row`] for the first refused line and
/// [`LegacyError::Io`] for an unreadable file or folder.
pub(super) fn read_ledgers(root: &Path, generation_dir: &Path) -> Result<Ledgers, LegacyError> {
    let committed = generation_dir.join("ledger");
    let local = generation_dir.join("local").join("ledger");
    let mut snapshots = jsonl_files(root, &committed.join(SNAPSHOTS))?;
    snapshots.sort();
    for pair in snapshots.windows(2) {
        if let [(first, _), (second, _)] = pair
            && first == second
        {
            return Err(LegacyError::Snapshots {
                ledger: first.clone(),
                files: snapshots
                    .iter()
                    .filter(|(stem, _)| stem == first)
                    .map(|(_, rel)| rel.clone())
                    .collect(),
            });
        }
    }
    let mut ledgers = Ledgers::default();
    for (stem, rel) in snapshots
        .into_iter()
        .chain(jsonl_files(root, &committed)?)
        .chain(jsonl_files(root, &local)?)
    {
        ledgers.read(root, &stem, rel)?;
    }
    Ok(ledgers)
}

/// Reads the committed change history, then the local one; either may be
/// absent.
///
/// # Errors
///
/// [`LegacyError::Row`] for the first refused line and [`LegacyError::Io`]
/// for an unreadable file.
pub(super) fn read_history(
    root: &Path,
    generation_dir: &Path,
) -> Result<Vec<Source<ChangeRow>>, LegacyError> {
    let change = Path::new("history").join("change.jsonl");
    [
        generation_dir.join(&change),
        generation_dir.join("local").join(&change),
    ]
    .into_iter()
    .filter(|rel| root.join(rel).is_file())
    .map(|rel| read_rows(root, rel))
    .collect()
}

/// Lists the `.jsonl` files of the folder `root/rel_dir` as their
/// collection name (the file name up to its first dot) and their path
/// relative to `root`, sorted by name; an absent folder has none.
fn jsonl_files(root: &Path, rel_dir: &Path) -> Result<Vec<(String, PathBuf)>, LegacyError> {
    let io = |error: std::io::Error| LegacyError::Io {
        path: rel_dir.to_path_buf(),
        reason: error.to_string(),
    };
    let entries = match fs::read_dir(root.join(rel_dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io(error)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        if Path::new(&name).extension().is_none_or(|ext| ext != JSONL)
            || !entry.file_type().map_err(io)?.is_file()
        {
            continue;
        }
        let Some(stem) = name.to_str().and_then(|name| name.split('.').next()) else {
            return Err(LegacyError::UnknownLedger { file: rel });
        };
        files.push((stem.to_owned(), rel));
    }
    files.sort();
    Ok(files)
}
