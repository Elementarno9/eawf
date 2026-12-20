//! The import journal `.ea/local/runtime/import/journal.jsonl`: one row per
//! step start, end or failure, keyed by the generation id of the tree being
//! read, so a rerun resumes after the last step its own import finished and
//! the rows of another import in the same repository stay as they are.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Repo, RuntimeKind};
use eawf_model::seal::{FormError, UtcTimestamp};
use serde::{Deserialize, Serialize};

use super::native;

/// One step of an import, in the order the steps run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Step {
    /// Step 0: the preconditions.
    #[serde(rename = "0")]
    Preconditions,
    /// Step 1: the class of the repository.
    #[serde(rename = "1")]
    Detect,
    /// Step 2: the generation of each tree read.
    #[serde(rename = "2")]
    Generation,
    /// Step 3: the counts, the sources and the `state` stream.
    #[serde(rename = "3")]
    State,
    /// Step 3b: the key collisions of a hand-over.
    #[serde(rename = "3b")]
    Collisions,
    /// Step 4: the seals and the Decision file.
    #[serde(rename = "4")]
    Seals,
    /// Step 5: the last release.
    #[serde(rename = "5")]
    Release,
    /// Step 6: the lease worktrees.
    #[serde(rename = "6")]
    Leases,
    /// Step 7: the tidy of the 0.7 layout.
    #[serde(rename = "7")]
    Tidy,
    /// Step 8: the removal of the committed 0.7 paths.
    #[serde(rename = "8")]
    Remove,
    /// Step 9: the configuration and rule files.
    #[serde(rename = "9")]
    Config,
    /// Step 10: the managed `.gitignore` and `.gitattributes` blocks.
    #[serde(rename = "10")]
    Blocks,
    /// Step 11: the leak gate and the staging.
    #[serde(rename = "11")]
    Gate,
}

impl Step {
    /// Every step, in the order the steps run.
    pub const ALL: [Self; 13] = [
        Self::Preconditions,
        Self::Detect,
        Self::Generation,
        Self::State,
        Self::Collisions,
        Self::Seals,
        Self::Release,
        Self::Leases,
        Self::Tidy,
        Self::Remove,
        Self::Config,
        Self::Blocks,
        Self::Gate,
    ];

    /// Returns the step's number as spec and journal write it, such as `3b`.
    #[must_use]
    pub const fn number(self) -> &'static str {
        match self {
            Self::Preconditions => "0",
            Self::Detect => "1",
            Self::Generation => "2",
            Self::State => "3",
            Self::Collisions => "3b",
            Self::Seals => "4",
            Self::Release => "5",
            Self::Leases => "6",
            Self::Tidy => "7",
            Self::Remove => "8",
            Self::Config => "9",
            Self::Blocks => "10",
            Self::Gate => "11",
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.number())
    }
}

/// Where a step stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The step began.
    Started,
    /// The step ended and its end condition holds.
    Done,
    /// The step stopped the import.
    Failed,
}

/// One journal line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalRow {
    /// The generation id of the tree the import reads.
    pub import: String,
    /// The step.
    pub step: Step,
    /// Where it stands.
    pub status: Status,
    /// When the row was written.
    pub at: UtcTimestamp,
}

/// Why the journal could not be read or appended to.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// The file or its folder cannot be read or written.
    #[error("{}: {reason}", path.display())]
    Io {
        /// The journal file or its folder.
        path: PathBuf,
        /// The system's message.
        reason: String,
    },
    /// A line is not a journal row.
    #[error("{} line {line}: {reason}", path.display())]
    Row {
        /// The journal file.
        path: PathBuf,
        /// The line's number, from 1.
        line: usize,
        /// What the line breaks.
        reason: String,
    },
    /// The system clock is before 1970 or past 9999.
    #[error("system clock: {reason}")]
    Clock {
        /// What is wrong with the clock.
        reason: String,
    },
}

/// The journal rows of one import, open for appending.
#[derive(Debug)]
pub struct Journal {
    repo: Repo,
    path: PathBuf,
    import: String,
    last_done: Option<Step>,
}

impl Journal {
    /// The journal file, relative to the main checkout.
    #[must_use]
    pub fn relative_path() -> PathBuf {
        native(Repo::IMPORT_DIR_REL).join("journal.jsonl")
    }

    /// Reads the journal of `repo` and keeps the last step that the rows of
    /// `import` mark done; an absent file has no rows. Nothing is written.
    ///
    /// # Errors
    ///
    /// [`JournalError::Io`] when the file cannot be read and
    /// [`JournalError::Row`] for the first line that is not a journal row.
    pub fn open(repo: &Repo, import: &str) -> Result<Self, JournalError> {
        let path = repo.main_root.join(Self::relative_path());
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => return Err(io_error(&path, &error)),
        };
        let mut last_done = None;
        for (index, line) in text.lines().enumerate() {
            let row: JournalRow =
                serde_json::from_str(line).map_err(|error| JournalError::Row {
                    path: path.clone(),
                    line: index + 1,
                    reason: error.to_string(),
                })?;
            if row.import == import && row.status == Status::Done {
                last_done = Some(row.step);
            }
        }
        Ok(Self {
            repo: repo.clone(),
            path,
            import: import.to_owned(),
            last_done,
        })
    }

    /// The last step this import's rows mark done; a rerun resumes after
    /// it.
    #[must_use]
    pub const fn last_done(&self) -> Option<Step> {
        self.last_done
    }

    /// Appends one row for `step` and syncs it, creating the import folder
    /// as a private one when it is absent.
    ///
    /// # Errors
    ///
    /// [`JournalError::Io`] when the folder or the file cannot be written
    /// and [`JournalError::Clock`] when the time cannot be written.
    pub fn record(&mut self, step: Step, status: Status) -> Result<(), JournalError> {
        let row = JournalRow {
            import: self.import.clone(),
            step,
            status,
            at: now()?,
        };
        // Serializing a row of strings and unit variants cannot fail.
        let mut line = serde_json::to_string(&row).unwrap_or_default();
        line.push('\n');
        let folder = self
            .repo
            .runtime(RuntimeKind::Import)
            .map_err(|error| io_error(&self.repo.main_root, &error))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| io_error(&folder, &error))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_data())
            .map_err(|error| io_error(&self.path, &error))?;
        if status == Status::Done {
            self.last_done = Some(step);
        }
        Ok(())
    }
}

fn io_error(path: &Path, error: &std::io::Error) -> JournalError {
    JournalError::Io {
        path: path.to_path_buf(),
        reason: error.to_string(),
    }
}

/// Returns the current time as an RFC 3339 UTC time to the second.
///
/// # Errors
///
/// [`JournalError::Clock`] when the clock is before 1970 or past 9999.
pub(crate) fn now() -> Result<UtcTimestamp, JournalError> {
    let clock = |reason: String| JournalError::Clock { reason };
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| clock(error.to_string()))?
        .as_secs();
    utc_from_unix(seconds).map_err(|error| clock(error.to_string()))
}

/// Returns the UTC time `seconds` after 1970-01-01T00:00:00Z.
///
/// # Errors
///
/// [`FormError`] when the time is past 9999.
pub(crate) fn utc_from_unix(seconds: u64) -> Result<UtcTimestamp, FormError> {
    let (year, month, day) = civil_from_days(seconds / 86_400);
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
    )
    .parse()
}

/// Returns the days from 1970-01-01 to the proleptic Gregorian date
/// `year-month-day`, negative before it; the inverse of
/// [`civil_from_days`], by the same era arithmetic.
pub(crate) const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Count from 0000-03-01, so a leap day ends its 400-year era.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Returns the proleptic Gregorian `(year, month, day)` of `days` after
/// 1970-01-01, by the era arithmetic of Howard Hinnant's `civil_from_days`.
const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Shift the start to 0000-03-01, so a leap day ends its 400-year era.
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}
