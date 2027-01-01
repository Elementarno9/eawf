//! The hub wire protocol version and the `daemon.ping` and
//! `daemon.status` answers, shared by the hub that sends them and every
//! client that checks them.

use std::fs::Metadata;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::keys::{BatchKey, TaskKey};
use crate::seal::UtcTimestamp;
use crate::status::{BatchStatus, TaskStatus};

/// The wire protocol version, `<major>.<minor>`, that `daemon.ping`
/// reports. It moves independently of the package version: a client
/// refuses another major and tolerates a higher minor.
pub const PROTOCOL: &str = "1.0";

/// The parameters of `daemon.ping`: none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PingParams {}

/// The answer to `daemon.ping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PingResult {
    /// The hub's wire protocol version, `<major>.<minor>`.
    pub protocol: String,
    /// Whether the hub still recovers a repository.
    pub state: HubState,
    /// The executable file the hub was started from, as it was when the
    /// hub started; absent for a hub served inside another process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<HubExecutable>,
}

/// The readiness `daemon.ping` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubState {
    /// A repository's recovery is running; its requests wait.
    Recovering,
    /// Every loaded repository is ready.
    Ready,
}

/// The parameters of `daemon.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    /// The absolute working directory of the client; with it the answer
    /// adds where the repository it lies in stands.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
}

/// The answer to `daemon.status`: the hub's identity and uptime, and with
/// a `cwd` the repository's status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusResult {
    /// The hub's process id.
    pub pid: u32,
    /// The hub's package version.
    pub version: String,
    /// The wire protocol version, `<major>.<minor>`.
    pub protocol_version: String,
    /// When the hub started.
    pub started_at: UtcTimestamp,
    /// How long the hub has run, in seconds.
    pub uptime_seconds: f64,
    /// The `seq` of the repository's last `state` record; empty without
    /// `cwd`, `"0"` for a repository with none.
    pub last_event_id: String,
    /// Where the repository stands; absent without `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeStatus>,
}

/// The identity of the executable file a hub was started from: a client
/// that finds another length or modification time at the same path knows
/// the hub runs an older build than the file now installed there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubExecutable {
    /// The canonical path of the file.
    pub path: PathBuf,
    /// The file's length in bytes.
    pub len: u64,
    /// The file's modification time, in nanoseconds after 1970-01-01 UTC.
    pub modified_ns: u64,
}

impl HubExecutable {
    /// Returns the identity of the file at `path` whose metadata is
    /// `metadata`, or `None` when the platform reports no modification
    /// time or one outside 1970 to 2554.
    #[must_use]
    pub fn from_metadata(path: PathBuf, metadata: &Metadata) -> Option<Self> {
        let since = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            path,
            len: metadata.len(),
            modified_ns: u64::try_from(since.as_nanos()).ok()?,
        })
    }
}

/// Where a repository stands: its active Milestone and its open Tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeStatus {
    /// The first ACTIVE Milestone by key.
    pub active_milestone: Option<String>,
    /// How many Tasks are open: in no terminal status and not dropped.
    pub open_task_count: u64,
    /// Every open Task, by key.
    pub open_tasks: Vec<String>,
    /// The Batch the active Milestone is at; absent when the hub runs none
    /// of its Batches, as once the last one is COMPLETED.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchProgress>,
}

/// Where a Batch stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchProgress {
    /// The Batch.
    pub key: BatchKey,
    /// The Batch's status.
    pub status: BatchStatus,
    /// Its Tasks, in plan order.
    pub tasks: Vec<TaskProgress>,
    /// What it waits for, one line each.
    pub waits_for: Vec<String>,
}

/// One Task of a [`BatchProgress`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskProgress {
    /// The Task.
    pub key: TaskKey,
    /// The Task's status.
    pub status: TaskStatus,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{HubExecutable, HubState, PingResult};

    #[test]
    fn ping_result_reads_exactly_protocol_and_state() {
        let ready: PingResult =
            serde_json::from_value(json!({ "protocol": "1.0", "state": "ready" })).unwrap();
        assert_eq!(ready.state, HubState::Ready);
        let recovering: PingResult =
            serde_json::from_value(json!({ "protocol": "1.0", "state": "recovering" })).unwrap();
        assert_eq!(recovering.state, HubState::Recovering);
        let extra = json!({ "protocol": "1.0", "state": "ready", "pid": 7 });
        assert!(serde_json::from_value::<PingResult>(extra).is_err());
        let unknown = json!({ "protocol": "1.0", "state": "starting" });
        assert!(serde_json::from_value::<PingResult>(unknown).is_err());
    }

    #[test]
    fn ping_result_reads_the_hubs_executable_with_its_closed_fields() {
        let started = json!({ "path": "/opt/eawf/bin/eawfd", "len": 7, "modified_ns": 9 });
        let ping: PingResult = serde_json::from_value(
            json!({ "protocol": "1.0", "state": "ready", "executable": started }),
        )
        .unwrap();
        assert_eq!(
            ping.executable,
            Some(HubExecutable {
                path: "/opt/eawf/bin/eawfd".into(),
                len: 7,
                modified_ns: 9,
            })
        );
        let mut extra = started;
        extra["inode"] = json!(3);
        let ping = json!({ "protocol": "1.0", "state": "ready", "executable": extra });
        assert!(serde_json::from_value::<PingResult>(ping).is_err());
    }
}
