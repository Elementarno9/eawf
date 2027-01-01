//! The status snapshot of one repository: `status.json` in the snapshot
//! cache, which hooks and the status line read without waiting on the
//! hub. The writer is told of every committed record and rewrites the file
//! at most once per [`PACE`], always from the index as it stands, so the
//! last write after a burst carries the last committed `seq`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use eawf_layout::private_file_options;
use eawf_model::keys::ProjectCode;
use eawf_model::status::{Lifecycle as _, MilestoneStatus, TaskStatus};
use eawf_store::record::EntityRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime};

use crate::index::{EntityKind, Index, is_terminal};

/// The snapshot format written into `schema`.
pub const SCHEMA: u32 = 1;

/// The snapshot's file name in the snapshot cache folder.
pub const STATUS_FILE: &str = "status.json";

/// The shortest time between two rewrites of the file.
pub const PACE: Duration = Duration::from_millis(500);

/// The most characters of a question title the snapshot carries, the
/// title cap of a question set.
const TITLE_MAX: usize = 72;

/// The legacy collections whose rows wait for an operator answer, each
/// with the statuses of a row still waiting, as the importer carries them
/// from 0.7.4: a pending action is CREATED before any surface showed it
/// and WAITING once one did, and SEALED once answered; an open question
/// waits while `open` or `blocked`, and `answered`, `auto_resolved`,
/// `sealed` and `dropped` close it. No native question record exists in
/// the log yet.
const WAITING: [(&str, &[&str]); 2] = [
    ("open_question", &["open", "blocked"]),
    ("pending_action", &["CREATED", "WAITING"]),
];

/// The contents of `status.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// The snapshot format, [`SCHEMA`].
    pub schema: u32,
    /// The `seq` of the last `state` record it reflects; 0 before any.
    pub seq: u64,
    /// The write time, RFC 3339 in UTC.
    pub written_at: String,
    /// The open Milestone; `None` when none is open.
    pub milestone: Option<MilestoneRef>,
    /// The Tasks whose status has a lifecycle edge left.
    pub tasks_open: u32,
    /// The questions waiting for an answer.
    pub questions_open: u32,
    /// The oldest waiting question; `None` when none waits.
    pub question_oldest: Option<QuestionRef>,
    /// The live Runs; `None`, written `null`, while it is unknown: until
    /// the repository's run stream is first read, which building a
    /// snapshot never does.
    pub runs_live: Option<u32>,
    /// The budget interlock's state.
    pub budget: Budget,
    /// The hook failure rows not acknowledged yet.
    pub hooks_failed: u32,
    /// The host's usage limits; `None` until a usage report is fetched.
    pub usage_limits: Option<UsageLimits>,
}

/// The open Milestone of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MilestoneRef {
    /// Its key.
    pub key: String,
    /// Its status.
    pub status: String,
}

/// The oldest waiting question of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionRef {
    /// Its key.
    pub key: String,
    /// The project asking it.
    pub project: String,
    /// Its title, at most 72 characters.
    pub title: String,
    /// When it was asked, as its row records it.
    pub asked_at: String,
}

/// The budget interlock's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// The amount spent.
    pub spent: f64,
    /// The cap; `None` when no cap is set.
    pub cap: Option<f64>,
}

/// The host's usage limits as its usage report gave them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageLimits {
    /// When the report was fetched, in Unix seconds.
    pub fetched_at: u64,
    /// The report's source, `sdk_usage_report`.
    pub source: String,
    /// One row per limit.
    pub rows: Vec<UsageRow>,
}

/// One limit of a usage report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRow {
    /// The limit's kind.
    pub kind: String,
    /// The group it belongs to.
    pub group: String,
    /// The share used, in percent.
    pub percent: f64,
    /// When it resets.
    pub resets_at: Option<String>,
    /// The model it is scoped to.
    pub model: Option<String>,
    /// Its severity.
    pub severity: String,
    /// The report's own factor for a scoped limit.
    pub scale: Option<f64>,
}

impl Status {
    /// Builds the snapshot of `index` for the repository `project`,
    /// stamped `written_at`. No budget interlock, hook health or usage
    /// report reaches the index yet, so those fields hold their empty
    /// values; `runs_live` is unknown until a Run use loads the run
    /// stream.
    #[must_use]
    pub fn of(index: &Index, project: &ProjectCode, written_at: String) -> Self {
        let waiting: Vec<(&str, &Value)> = WAITING
            .iter()
            .flat_map(|(collection, statuses)| {
                index
                    .entities(collection)
                    .filter(|(_, row)| statuses.contains(&text(row, "status")))
            })
            .collect();
        let question_oldest = waiting
            .iter()
            .min_by_key(|(_, row)| text(row, "created_at"))
            .map(|(key, row)| QuestionRef {
                key: (*key).to_owned(),
                project: project.as_str().to_owned(),
                title: text(row, "question").chars().take(TITLE_MAX).collect(),
                asked_at: text(row, "created_at").to_owned(),
            });
        Self {
            schema: SCHEMA,
            seq: index.last_seq().unwrap_or(0),
            written_at,
            milestone: open_milestone(index),
            tasks_open: saturate(
                index
                    .tasks()
                    .filter(|(_, status)| is_open_task(status))
                    .count(),
            ),
            questions_open: saturate(waiting.len()),
            question_oldest,
            // Building a snapshot never reads the run stream, so the ready
            // path stays short.
            runs_live: index
                .runs_loaded()
                .map(|runs| saturate(index.runs_live(runs))),
            budget: Budget {
                spent: 0.0,
                cap: None,
            },
            hooks_failed: 0,
            usage_limits: None,
        }
    }
}

/// Starts the writer of `path`, the snapshot of `project`: it writes once
/// at start, then once after each notice on `changes`, at most once per
/// `pace`, and ends once the sender of `changes` is dropped and the last
/// notice is written. A failed write is logged; the next notice tries
/// again.
pub(crate) fn spawn(
    path: PathBuf,
    project: ProjectCode,
    index: Arc<RwLock<Index>>,
    mut changes: watch::Receiver<()>,
    pace: Duration,
) {
    changes.mark_changed();
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            let status = {
                let index = index.read().unwrap_or_else(PoisonError::into_inner);
                Status::of(&index, &project, now_rfc3339())
            };
            let target = path.clone();
            match tokio::task::spawn_blocking(move || write(&target, &status)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, path = %path.display(), "status snapshot not written");
                }
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "status snapshot write did not finish");
                }
            }
            tokio::time::sleep(pace).await;
        }
    });
}

/// Writes `status` to `path` through a temporary file in the same folder
/// and a rename, so a reader sees the old file or the new one, never a
/// part. The snapshot is a cache any later write replaces, so nothing is
/// synced.
///
/// # Errors
///
/// Returns the operating system error of a file that cannot be written or
/// renamed; the temporary file is then removed.
fn write(path: &Path, status: &Status) -> io::Result<()> {
    let mut text = serde_json::to_vec(status).map_err(io::Error::other)?;
    text.push(b'\n');
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(&text))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        // Best effort: the write's own error is the one to report.
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Returns the open Milestone: the highest-keyed ACTIVE one without a
/// seal.
fn open_milestone(index: &Index) -> Option<MilestoneRef> {
    let active = MilestoneStatus::Active;
    last_milestone(index, active).map(|key| MilestoneRef {
        key,
        status: active.as_str().to_owned(),
    })
}

/// Returns the highest key among the Milestones, imported or admitted by
/// the hub, whose current status is `status` and that have no seal.
pub(crate) fn last_milestone(index: &Index, status: MilestoneStatus) -> Option<String> {
    let imported = index
        .entities("milestone")
        .map(|(key, row)| (key, text(row, "status")));
    let admitted = index.created_rows().filter_map(|row| match row {
        EntityRow::Milestone(row) => {
            Some((row.key.as_str(), MilestoneStatus::from(row.status).as_str()))
        }
        EntityRow::Track(_) | EntityRow::Batch(_) | EntityRow::Task(_) | EntityRow::Run(_) => None,
    });
    imported
        .chain(admitted)
        .filter(|(key, stored)| {
            let current = index
                .moved_status(EntityKind::Milestone, key)
                .unwrap_or(stored);
            current == status.as_str() && index.seal(key).is_none()
        })
        .map(|(key, _)| key)
        .max()
        .map(str::to_owned)
}

/// Returns whether a Task of `status` is open: the status is one of the
/// model's and a lifecycle edge leaves it. A legacy status the model
/// lacks, such as `DROPPED`, has no edge left.
fn is_open_task(status: &str) -> bool {
    TaskStatus::ALL
        .iter()
        .find(|known| known.as_str() == status)
        .is_some_and(|known| !is_terminal(*known))
}

/// Returns the string field `field` of a legacy row; empty when absent or
/// not a string.
fn text<'a>(row: &'a Value, field: &str) -> &'a str {
    row.get(field).and_then(Value::as_str).unwrap_or("")
}

/// Narrows a count to the snapshot's u32 fields.
fn saturate(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Returns the current time, RFC 3339 in UTC.
fn now_rfc3339() -> String {
    let mut text = String::new();
    // Writing into a String cannot fail.
    let _ = SystemTime.format_time(&mut Writer::new(&mut text));
    text
}
