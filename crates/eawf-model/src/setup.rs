//! The document `eawf setup --json` and `eawf setup --plan` print, and the
//! record `setup.json` in a hub home of every file setup wrote there or
//! elsewhere, which an uninstall reads to remove only what setup wrote.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::seal::{UtcTimestamp, Version};

/// What `eawf setup` prints as JSON: one row per checklist item this build
/// holds, in checklist order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupEnvelope {
    /// The selected instance.
    pub instance: String,
    /// The running binary's version.
    pub version: Version,
    /// One row per item, in checklist order; an item this build does not
    /// hold has no row.
    pub rows: Vec<SetupRow>,
    /// The next command for the operator to run.
    pub next: String,
}

/// One checklist item: what its check found and what setup did about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupRow {
    /// The item id, such as `git`.
    pub item: String,
    /// The state after the run; before it under `--plan`.
    pub status: SetupStatus,
    /// What the check found.
    pub detail: String,
    /// The exact command or action that fixes the item; `None` when there
    /// is nothing to fix or nothing eawf can name.
    pub fix: Option<String>,
    /// The question the item asks; `None` when it asks nothing.
    pub question: Option<SetupQuestion>,
    /// What setup did.
    pub action: SetupAction,
}

/// The state of one checklist item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SetupStatus {
    /// Nothing to do.
    Ok,
    /// eawf cannot work until it is fixed; setup exits 1.
    Missing,
    /// eawf works with less than it could.
    Degraded,
}

/// What setup did about one checklist item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SetupAction {
    /// The item asks nothing, so nothing was done.
    None,
    /// The item's question waits for an answer: under `--plan`, without a
    /// terminal, or with `--no-input`.
    Planned,
    /// The answer was applied.
    Fixed,
    /// The answer chose to change nothing.
    Declined,
    /// Applying the answer failed; the detail names why.
    Failed,
}

/// The one question a checklist item asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupQuestion {
    /// The question id: its row's item id, which `--answer` names before
    /// `=`.
    pub id: String,
    /// The question with its preview: the file, key and value it writes,
    /// or the command it runs.
    pub text: String,
    /// The options, in the order offered.
    pub options: Vec<SetupOption>,
}

/// One option of a setup question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupOption {
    /// The option id, which `--answer` names after `=`.
    pub id: String,
    /// The option as the operator reads it.
    pub label: String,
    /// Whether this is the recommended option.
    pub recommended: bool,
}

/// The file `setup.json` in a hub home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupRecord {
    /// The version of the binary that last wrote the record.
    pub version: Version,
    /// One row per file setup wrote, at most one per path.
    pub written: Vec<SetupWritten>,
}

/// One file setup wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupWritten {
    /// The item that wrote it.
    pub item: String,
    /// The file, absolute.
    pub path: PathBuf,
    /// When it was last written.
    pub at: UtcTimestamp,
}
