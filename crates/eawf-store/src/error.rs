//! The one error type of the store, each variant mapped to one refusal code.

use std::path::PathBuf;

use eawf_config::load::LoadError;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;

use crate::committed::CommittedRefusal;
use crate::record::{Kind, WriterInfo};

/// Every refusal the store reports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// A log line fails the closed shape of its envelope or of the payload
    /// its kind selects.
    #[error("log record{}{}: {reason}", seq_part(*.seq), field_part(.field.as_deref()))]
    Record {
        /// The line's `seq`, when the line carries a readable one.
        seq: Option<u64>,
        /// The dotted path of the refused field, such as `data.path`;
        /// `None` when the line as a whole is refused.
        field: Option<String>,
        /// What the field or line breaks.
        reason: String,
    },
    /// A record cannot be written as JSON or hashed into its id.
    #[error("log record of kind {kind}: cannot encode it: {reason}")]
    Encode {
        /// The record's kind.
        kind: &'static str,
        /// The encoder's message.
        reason: String,
    },
    /// A `run` record is over its stream's cap; it is refused whole, never
    /// truncated, and nothing is appended.
    #[error("log record of kind {kind} is {bytes} bytes, over the cap of {cap}")]
    RecordTooLarge {
        /// The refused record's kind.
        kind: Kind,
        /// The length of its line in bytes, newline excluded.
        bytes: usize,
        /// The stream's cap in bytes.
        cap: usize,
    },
    /// A caller asked to append a kind only the log itself writes.
    #[error("log record of kind {kind} is written by the log only")]
    ReservedKind {
        /// The refused kind.
        kind: Kind,
    },
    /// A segment file breaks the hash chain or the line form.
    #[error("log file {file}{}{}: {defect}", segment_part(.segment.as_deref()), seq_part(*.seq))]
    Chain {
        /// The segment file's name, such as `run-2027-02.jsonl`.
        file: String,
        /// The segment the line belongs to, as its `segment.open` names
        /// it; `None` before the file's first header is read.
        segment: Option<String>,
        /// The line's `seq`, or the `seq` its position expects when the
        /// line has no readable one; `None` when only the file's last
        /// line was read, so its position is unknown.
        seq: Option<u64>,
        /// What the line breaks.
        defect: ChainDefect,
    },
    /// A filesystem call on a log or blob file failed.
    #[error("{}: {reason}", path.display())]
    Io {
        /// The file or folder the call touched.
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// Another open file, in this process or another, holds the store's
    /// exclusive writer lock; nothing was read or written.
    #[error("{}: another writer holds the store's lock", path.display())]
    LockHeld {
        /// The lock file.
        path: PathBuf,
    },
    /// The system clock reads a time a log line cannot carry: before 1970
    /// or after the year 9999.
    #[error("the system clock is out of range: {reason}")]
    Clock {
        /// Why the time cannot be written.
        reason: String,
    },
    /// The store's found format is above the newest this binary reads;
    /// nothing was read or written.
    #[error(
        "store_format_newer: {} was written by {}; this eawf {} reads up to format {}",
        .0.project,
        written_by(.0.by.as_ref(), .0.found),
        .0.this.version,
        .0.reads_up_to
    )]
    FormatNewer(Box<FormatRefusal>),
    /// The store's found format is below the oldest this binary reads;
    /// nothing was read or written.
    #[error(
        "store_format_newer: {} was written by {}; this eawf {} reads up to format {}; run eawf store upgrade {} with a newer eawf",
        .0.project,
        written_by(.0.by.as_ref(), .0.found),
        .0.this.version,
        .0.reads_up_to,
        .0.project
    )]
    FormatOlder(Box<FormatRefusal>),
    /// A write to a store of a readable format older than the one this
    /// binary writes; nothing was written.
    #[error(
        "store_upgrade_required: {project} is format {found}; run eawf store upgrade {project}"
    )]
    UpgradeRequired {
        /// The repository.
        project: ProjectCode,
        /// The store's found format.
        found: u32,
    },
    /// A store upgrade asked without the operator's approval; nothing was
    /// written.
    #[error(
        "store_upgrade_required: {project} is format {found}; raising it to format {write} needs the operator's approval"
    )]
    UpgradeUnapproved {
        /// The repository.
        project: ProjectCode,
        /// The store's found format.
        found: u32,
        /// The format the upgrade would raise it to.
        write: u32,
    },
    /// A seal file fails the closed seal model, so its format is unknown.
    #[error("{}: {reason}", path.display())]
    Seal {
        /// The seal file.
        path: PathBuf,
        /// What the file breaks.
        reason: String,
    },
    /// The repository configuration file fails its load, so the format
    /// its `schema_version` declares is unknown.
    #[error("{error}")]
    Config {
        /// The load's refusal.
        error: LoadError,
    },
    /// The writer's queue holds as many mutations as it takes; the record
    /// was not queued and never reaches the log.
    #[error("busy: {project} writer queue is full; retry")]
    Busy {
        /// The repository whose writer is full.
        project: ProjectCode,
    },
    /// The write group holding the record failed to write or sync and was
    /// cut back to the last synced length; no record of the group was
    /// acknowledged.
    #[error("the write group was rolled back: {cause}")]
    GroupFailed {
        /// The write or sync failure that failed the group.
        cause: Box<StoreError>,
    },
    /// The writer thread ended before it answered, which happens only when
    /// it panicked.
    #[error("the store writer stopped before it answered")]
    WriterStopped,
    /// A write the committed-tier guard refused; nothing was written.
    #[error("committed_write_refused: {}: {reason}", path.display())]
    CommittedWriteRefused {
        /// The refused path.
        path: PathBuf,
        /// Why the guard refused it.
        reason: CommittedRefusal,
    },
    /// A seal or Decision row refused by its model before anything was
    /// written, carrying the model's own code, such as `ruling_too_long`.
    #[error("{}", .0.message)]
    Refused(Box<DomainError>),
    /// A line of the Decision file fails its model.
    #[error("{} line {line}: {}", path.display(), error.message)]
    Decision {
        /// The Decision file.
        path: PathBuf,
        /// The line's number, from 1.
        line: usize,
        /// The model's refusal.
        error: Box<DomainError>,
    },
}

/// Why a store's format is out of the range this binary reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatRefusal {
    /// The repository.
    pub project: ProjectCode,
    /// The highest format of its segment headers, seals and configuration
    /// file.
    pub found: u32,
    /// The writer a segment header of the found format names; `None` when
    /// only a seal or the configuration file carries it.
    pub by: Option<WriterInfo>,
    /// The running binary.
    pub this: WriterInfo,
    /// The newest format the running binary reads.
    pub reads_up_to: u32,
}

/// How a log line breaks the chain or the line form.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainDefect {
    /// The line is not UTF-8 or fails its closed record shape.
    #[error("unreadable line: {0}")]
    Unreadable(String),
    /// The file's last line has no newline: a write was cut short.
    #[error("the last line has no newline")]
    Unterminated,
    /// The file's first line is not a `segment.open` of this stream.
    #[error("the file does not open with segment.open of its stream")]
    NoSegmentOpen,
    /// A header names another segment than its file.
    #[error("segment.open names segment {found}")]
    SegmentName {
        /// The segment the header names.
        found: String,
    },
    /// The line's kind belongs to the other stream.
    #[error("a {0} record is outside its stream")]
    WrongStream(Kind),
    /// The line's `seq` is not one above the line before it.
    #[error("expected seq {expected}")]
    SeqGap {
        /// The `seq` the line's position requires.
        expected: u64,
    },
    /// The line's `prev` is not the digest of the line before it.
    #[error("prev is not the digest of the line before it")]
    Prev,
    /// A header's `prev_segment_head` is not the digest of the line before
    /// it.
    #[error("prev_segment_head is not the digest of the line before it")]
    SegmentHead,
}

impl StoreError {
    /// Returns the refusal code this error carries in `errors[].code`;
    /// its exit status follows from [`ErrorCode::exit`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            // The closed code set has no traversal, encoding, size, log
            // integrity, filesystem, lock, clock or stopped-writer code;
            // each is a record or a log file failing its schema.
            Self::Record { .. }
            | Self::Encode { .. }
            | Self::RecordTooLarge { .. }
            | Self::ReservedKind { .. }
            | Self::Chain { .. }
            | Self::Io { .. }
            | Self::LockHeld { .. }
            | Self::Clock { .. }
            | Self::Seal { .. }
            | Self::WriterStopped => ErrorCode::SchemaValidationFailed,
            Self::FormatNewer(_) | Self::FormatOlder(_) => ErrorCode::StoreFormatNewer,
            Self::UpgradeRequired { .. } | Self::UpgradeUnapproved { .. } => {
                ErrorCode::StoreUpgradeRequired
            }
            Self::Config { error } => error.code(),
            Self::Busy { .. } => ErrorCode::Busy,
            Self::GroupFailed { cause } => cause.code(),
            Self::CommittedWriteRefused { .. } => ErrorCode::CommittedWriteRefused,
            Self::Refused(error) | Self::Decision { error, .. } => error.code,
        }
    }

    pub(crate) fn io(path: &std::path::Path, error: &std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }
    }
}

/// Names the writer of a store's found format: `eawf <version> (instance
/// <name>, format <N>)`, with `unknown` for a format no segment header
/// names.
fn written_by(by: Option<&WriterInfo>, format: u32) -> String {
    let (version, instance) = by.map_or(("unknown", "unknown"), |by| {
        (by.version.as_str(), by.instance.as_str())
    });
    format!("eawf {version} (instance {instance}, format {format})")
}

fn seq_part(seq: Option<u64>) -> String {
    seq.map(|seq| format!(" seq {seq}")).unwrap_or_default()
}

fn field_part(field: Option<&str>) -> String {
    field
        .map(|field| format!(" field {field}"))
        .unwrap_or_default()
}

fn segment_part(segment: Option<&str>) -> String {
    segment
        .map(|segment| format!(" segment {segment}"))
        .unwrap_or_default()
}
