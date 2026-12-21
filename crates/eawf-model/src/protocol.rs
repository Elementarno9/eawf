//! The hub wire protocol version and the `daemon.ping` and
//! `daemon.status` answers, shared by the hub that sends them and every
//! client that checks them.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::seal::UtcTimestamp;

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
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{HubState, PingResult};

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
}
