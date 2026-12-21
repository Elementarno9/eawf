//! The refusals of the 0.7.4 readers, each naming the file it read.

use std::path::PathBuf;

use eawf_layout::Class;
use eawf_model::error::ErrorCode;

/// Why a 0.7.4 tree could not be read; nothing is ever written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LegacyError {
    /// The repository is not a 0.7 tree, so it has no generation to read.
    #[error("{} is a {class:?} tree, not a 0.7 tree", main_root.display())]
    NotLegacy {
        /// The main checkout that was classed.
        main_root: PathBuf,
        /// The class the managed test gave it.
        class: Class,
    },
    /// A file every 0.7.4 tree holds is absent.
    #[error("{}: missing", file.display())]
    Missing {
        /// The file, relative to the main checkout.
        file: PathBuf,
    },
    /// A file or folder cannot be read.
    #[error("{}: {reason}", path.display())]
    Io {
        /// The file or folder, relative to the main checkout.
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// A JSON document (a marker, the selection or the generation
    /// document) breaks its closed shape.
    #[error("{}: {defect}", file.display())]
    Document {
        /// The file, relative to the main checkout.
        file: PathBuf,
        /// What the document breaks.
        defect: RowDefect,
    },
    /// One line of a ledger, history or store file breaks its closed shape.
    #[error("{} line {line}: {defect}", file.display())]
    Row {
        /// The file, relative to the main checkout.
        file: PathBuf,
        /// The line's number, from 1.
        line: usize,
        /// What the line breaks.
        defect: RowDefect,
    },
    /// The marker and the selection name different generations.
    #[error("generation_mismatch: the marker names {marker} but selected.json names {selected}")]
    GenerationMismatch {
        /// The generation the marker names.
        marker: String,
        /// The generation selected.json names.
        selected: String,
    },
    /// The selection's manifest digest does not address its generation,
    /// or differs from the one the marker pins.
    #[error(
        "selected.json: manifest digest {digest} does not address {generation} pinned by the marker as {pinned}"
    )]
    SelectedDigest {
        /// The generation selected.json names.
        generation: String,
        /// The manifest digest selected.json holds.
        digest: String,
        /// The manifest digest the marker holds.
        pinned: String,
    },
    /// A ledger file names no collection a 0.7.4 generation holds.
    #[error("{}: not a 0.7.4 ledger", file.display())]
    UnknownLedger {
        /// The file, relative to the main checkout.
        file: PathBuf,
    },
    /// More than one sealed snapshot claims one ledger, so the order of its
    /// lines is undefined, as 0.7.4 also refuses.
    #[error("ledger {ledger} has {} snapshots", files.len())]
    Snapshots {
        /// The ledger's collection name.
        ledger: String,
        /// The snapshot files, relative to the main checkout.
        files: Vec<PathBuf>,
    },
    /// The generation document holds more than one project row, or none
    /// and not exactly one repository row to name the project by.
    #[error("{}: {found} project rows, expected 1 or a single repository row", file.display())]
    ProjectRows {
        /// The generation document, relative to the main checkout.
        file: PathBuf,
        /// The number of project rows found.
        found: usize,
    },
    /// The rewrite pairs lead a commit back to itself, so it has no final
    /// commit.
    #[error("{} line {line}: commit {commit} is rewritten back into itself", file.display())]
    RewriteCycle {
        /// The rewrite map, relative to the main checkout.
        file: PathBuf,
        /// The line of the pair whose old commit closes the cycle.
        line: usize,
        /// That old commit.
        commit: String,
    },
}

/// How one line or document breaks its closed shape.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowDefect {
    /// One object holds the same key twice; the line is refused instead of
    /// keeping the last value, which would hide the first.
    #[error("duplicate key `{key}`")]
    DuplicateKey {
        /// The repeated key.
        key: String,
    },
    /// Not UTF-8 or not JSON, an unknown or missing field, a wrong type,
    /// or no shape of the collection matches.
    #[error("{reason}")]
    Shape {
        /// The parser's message.
        reason: String,
    },
    /// The file's last line has no newline: 0.7.4 refuses such a torn tail.
    #[error("the last line has no newline")]
    Unterminated,
}

impl LegacyError {
    /// Returns the refusal code this error carries in `errors[].code`; its
    /// exit status follows from [`ErrorCode::exit`].
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::NotLegacy { .. } => ErrorCode::UsageError,
            Self::GenerationMismatch { .. } => ErrorCode::GenerationMismatch,
            Self::Missing { .. }
            | Self::Io { .. }
            | Self::Document { .. }
            | Self::Row { .. }
            | Self::SelectedDigest { .. }
            | Self::UnknownLedger { .. }
            | Self::Snapshots { .. }
            | Self::ProjectRows { .. }
            | Self::RewriteCycle { .. } => ErrorCode::SchemaValidationFailed,
        }
    }
}
