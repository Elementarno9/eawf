//! The requests and results of the hub's control and settings operations:
//! `config.propose`, `hub.drain` and `daemon.shutdown`, shared by the hub
//! that serves them and every client that sends them.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::DomainError;
use crate::keys::{ProjectCode, QuestionKey};
use crate::seal::UtcTimestamp;

/// The parameters of `config.propose`: one change to one key of one
/// configuration layer file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigProposal {
    /// The key a retried request repeats; it also names the proposal.
    pub idempotency_key: String,
    /// The client's working directory, absolute; selects the repository
    /// whose repository or local file is written.
    pub cwd: PathBuf,
    /// The dotted catalogue key, `<p>` spelled out, such as
    /// `approvals.accept`.
    pub key: String,
    /// What to do to the key.
    pub op: ProposalOp,
    /// The value as a TOML literal, such as `3`, `"ask"` or `["a"]`; the
    /// item to add or remove for `add` and `remove`; absent for `unset`.
    #[serde(default)]
    pub value: Option<String>,
    /// The layer to write; absent means the key's natural layer: the
    /// repository file for a repository key, the user file otherwise.
    #[serde(default)]
    pub layer: Option<ProposalLayer>,
    /// Writes the user file's `projects.<CODE>` table instead.
    #[serde(default)]
    pub project: Option<ProjectCode>,
    /// Whether to answer what would happen without writing.
    #[serde(default)]
    pub dry_run: bool,
}

/// The change a proposal makes to its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposalOp {
    /// Sets the key to the value.
    Set,
    /// Removes the key from the layer.
    Unset,
    /// Adds the value to the key's list.
    Add,
    /// Removes the value from the key's list.
    Remove,
}

/// A layer a proposal names explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposalLayer {
    /// The user file of the instance.
    User,
    /// The repository's local file.
    Local,
}

/// The parameters of `hub.drain`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HubDrainParams {
    /// Whether to drain at once; refused while a Run is live.
    #[serde(default)]
    pub now: bool,
}

/// The parameters of `daemon.shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShutdownParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
}

/// The result of `config.propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigProposeAnswer {
    /// The proposal, named by its request's idempotency key.
    pub proposal_id: String,
    /// The file written or meant: repository-relative, or under `~` for
    /// the user file.
    pub file: String,
    /// The unified diff of the file; empty when nothing would change or
    /// the proposal was refused before a new text existed.
    pub diff: String,
    /// What happened.
    pub outcome: ProposeOutcome,
    /// The question a held proposal waits for; `None` until questions
    /// are filed.
    pub question: Option<QuestionKey>,
    /// Why it was held or refused; empty when applied.
    pub errors: Vec<DomainError>,
    /// Whether this answers a retry of an earlier request.
    pub replayed: bool,
}

/// What became of a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProposeOutcome {
    /// Written; with `dry_run`, it would be written.
    Applied,
    /// It loosens a guarded key; nothing was written.
    HeldForQuestion,
    /// It failed validation; nothing was written.
    Refused,
}

/// The result of `store.upgrade`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreUpgradeAnswer {
    /// The repository.
    pub code: ProjectCode,
    /// The store's format before the upgrade.
    pub from_format: u32,
    /// The store's format after it; equal to `from_format` when there was
    /// nothing to upgrade.
    pub to_format: u32,
    /// The operator approval an upgrade waits for; `None` when none is
    /// asked.
    pub question: Option<QuestionKey>,
    /// The log segment the upgrade opened; `None` when it wrote nothing.
    pub segment: Option<String>,
}

/// The result of `hub.drain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HubDrainAnswer {
    /// The Runs still live when the drain began.
    pub live_runs: u32,
    /// When every writer was stopped; `None` while the drain waits.
    pub drained_at: Option<UtcTimestamp>,
}

/// The result of `daemon.shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShutdownResult {
    /// When every writer was stopped.
    pub shutdown_at: UtcTimestamp,
    /// Whether every live Run ended before the shutdown, so none is left
    /// for the next hub to reap.
    pub drained: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ConfigProposal, ConfigProposeAnswer, HubDrainAnswer, HubDrainParams, ProposalLayer,
        ProposalOp, ProposeOutcome, ShutdownParams, ShutdownResult, StoreUpgradeAnswer,
    };

    #[test]
    fn config_proposal_reads_its_fields_with_defaults_and_refuses_others() {
        let full: ConfigProposal = serde_json::from_value(json!({
            "idempotency_key": "k", "cwd": "/w", "key": "approvals.accept", "op": "set",
            "value": "\"ask\"", "layer": "user", "project": "ABC", "dry_run": true,
        }))
        .unwrap();
        assert_eq!(full.op, ProposalOp::Set);
        assert_eq!(full.layer, Some(ProposalLayer::User));
        assert!(full.dry_run);
        let bare: ConfigProposal = serde_json::from_value(json!({
            "idempotency_key": "k", "cwd": "/w", "key": "approvals.accept", "op": "unset",
        }))
        .unwrap();
        assert_eq!((bare.value, bare.layer, bare.project), (None, None, None));
        for refused in [
            json!({ "idempotency_key": "k", "cwd": "/w", "key": "a", "op": "edit" }),
            json!({ "idempotency_key": "k", "cwd": "/w", "key": "a", "op": "set", "layer": "repo" }),
            json!({ "idempotency_key": "k", "cwd": "/w", "key": "a", "op": "set", "extra": 1 }),
            json!({ "cwd": "/w", "key": "a", "op": "set" }),
        ] {
            assert!(serde_json::from_value::<ConfigProposal>(refused).is_err());
        }
    }

    #[test]
    fn drain_and_shutdown_params_read_only_their_fields() {
        let drain: HubDrainParams = serde_json::from_value(json!({})).unwrap();
        assert!(!drain.now);
        assert!(serde_json::from_value::<HubDrainParams>(json!({ "now": 1 })).is_err());
        let shutdown: ShutdownParams =
            serde_json::from_value(json!({ "idempotency_key": "k" })).unwrap();
        assert_eq!(shutdown.idempotency_key, "k");
        let window = json!({ "idempotency_key": "k", "timeout_seconds": 30 });
        assert!(serde_json::from_value::<ShutdownParams>(window).is_err());
    }

    #[test]
    fn answers_read_their_closed_shapes() {
        let held: ConfigProposeAnswer = serde_json::from_value(json!({
            "proposal_id": "k", "file": "~/c.toml", "diff": "", "outcome": "held_for_question",
            "question": null, "errors": [], "replayed": false,
        }))
        .unwrap();
        assert_eq!(held.outcome, ProposeOutcome::HeldForQuestion);
        let upgrade = json!({
            "code": "ABC", "from_format": 2, "to_format": 2, "question": null, "segment": null,
        });
        assert!(serde_json::from_value::<StoreUpgradeAnswer>(upgrade.clone()).is_ok());
        let mut extra = upgrade;
        extra["message"] = json!("ABC is at format 2; nothing to upgrade");
        assert!(serde_json::from_value::<StoreUpgradeAnswer>(extra).is_err());
        let drained = json!({ "live_runs": 0, "drained_at": "2026-12-20T00:00:00Z" });
        assert!(serde_json::from_value::<HubDrainAnswer>(drained).is_ok());
        let shutdown = json!({ "shutdown_at": "2026-12-20T00:00:00Z", "drained": true, "pid": 1 });
        assert!(serde_json::from_value::<ShutdownResult>(shutdown).is_err());
    }
}
