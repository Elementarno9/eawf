//! What one L4 replay reads and writes, resolved from the environment.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use crate::corpus::{self, CorpusError};
use crate::report::Report;

/// The scrubbed corpus subset committed beside the harness.
pub fn committed_corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/fixtures")
}

/// One replay of one recording.
#[derive(Debug)]
pub struct Replay {
    /// The folder that holds `corpus/<recording>/`.
    pub corpus: PathBuf,
    /// The folder of the recording replayed.
    pub recording: PathBuf,
    /// The report file written.
    pub report: PathBuf,
}

/// Why a replay wrote no report.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("the corpus has {} errors:\n{}", .0.len(), list(.0))]
    Corpus(Vec<CorpusError>),
    #[error("write the report {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
}

fn list(errors: &[CorpusError]) -> String {
    errors.iter().map(|error| format!("- {error}\n")).collect()
}

impl Replay {
    /// Resolves the replay from the variables `var` reads:
    /// `EAWF_PARITY_CORPUS` (default: the committed subset),
    /// `EAWF_PARITY_RECORDING` (default: the newest recording) and
    /// `EAWF_PARITY_REPORT` (default: `parity/report.json` in the target
    /// folder).
    ///
    /// # Errors
    ///
    /// Returns the corpus error of [`corpus::newest_recording`] when no
    /// recording is named and none can be found.
    pub fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, CorpusError> {
        let corpus = var("EAWF_PARITY_CORPUS").map_or_else(committed_corpus, PathBuf::from);
        let recording = match var("EAWF_PARITY_RECORDING") {
            Some(name) => corpus.join("corpus").join(name),
            None => corpus::newest_recording(&corpus)?,
        };
        let report = var("EAWF_PARITY_REPORT").map_or_else(
            // Integration tests see the test scratch folder only; the report
            // sits beside it in the target folder, wherever that is.
            || {
                Path::new(env!("CARGO_TARGET_TMPDIR"))
                    .join("..")
                    .join("parity")
                    .join("report.json")
            },
            PathBuf::from,
        );
        Ok(Self {
            corpus,
            recording,
            report,
        })
    }

    /// Loads the recording, classes every exchange and writes the report.
    ///
    /// # Returns
    ///
    /// The report written.
    ///
    /// # Errors
    ///
    /// Returns [`ReplayError::Corpus`] with every corpus error, before any
    /// exchange is classed and without writing a report, and
    /// [`ReplayError::Write`] when the report cannot be written.
    pub fn run(&self) -> Result<Report, ReplayError> {
        let exchanges = corpus::load(&self.recording).map_err(ReplayError::Corpus)?;
        let report = Report::not_served(&exchanges);
        report
            .write(&self.report)
            .map_err(|source| ReplayError::Write {
                path: self.report.clone(),
                source,
            })?;
        Ok(report)
    }
}
