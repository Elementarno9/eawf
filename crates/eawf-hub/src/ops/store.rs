//! The `store.upgrade` operation.
//!
//! A store this build opens is at the format it writes, because the
//! oldest format it reads is that same format; so the upgrade answers
//! that there is nothing to upgrade and writes nothing. A store outside
//! that range is refused by the open with its format refusal.

use eawf_model::error::{DomainError, ErrorCode, RefusedStatus};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::hub_control::StoreUpgradeAnswer;
use eawf_model::repo_ops::RepoCodeParams;
use eawf_store::format::UpgradeOutcome;
use serde_json::Value;

use super::{Call, Method, Reply, params, result};
use crate::jsonrpc::RpcError;
use crate::registry::{Refusal, Refused};
use crate::resolve::repo_for;

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "store.upgrade",
    handler: upgrade,
}];

// Once the oldest format read is below the one written, an opened store
// may need the operator-approved upgrade, which this module does not
// serve; the build fails here so that path is written first.
const _: () = assert!(FORMAT_READ_MIN == FORMAT_WRITE);

/// Serves `store.upgrade`: opens the registered repository `code`, which
/// recovers it when no request has loaded it and refuses a store outside
/// this build's formats, and answers that it is at the written format.
fn upgrade(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoCodeParams = params(call.params)?;
        let hub = call.hub;
        let code = request.code;
        let lookup = {
            let hub = std::sync::Arc::clone(&hub);
            let code = code.clone();
            tokio::task::spawn_blocking(move || {
                let registry = hub.registry.read()?;
                registry
                    .repos
                    .get(code.as_str())
                    .map(|entry| entry.main_root.clone())
                    .ok_or_else(|| {
                        Refusal::Domain(DomainError {
                            code: ErrorCode::RepoNotRegistered,
                            message: format!("{code} is not registered here"),
                            entity_ref: Some(code.as_str().to_owned()),
                            guard: None,
                            remediation: "run eawf repo list".to_owned(),
                        })
                    })
            })
            .await
            .map_err(|error| RpcError::Internal(error.to_string()))?
        };
        let main_root = match lookup {
            Ok(main_root) => main_root,
            Err(refusal) => return refused(refusal),
        };
        let state = match repo_for(&hub, &main_root).await {
            Ok(state) => state,
            Err(refusal) => return refused(refusal),
        };
        let answer = StoreUpgradeAnswer {
            code: state.project().clone(),
            from_format: FORMAT_WRITE,
            to_format: FORMAT_WRITE,
            question: None,
            segment: None,
        };
        tracing::info!(project = answer.code.as_str(), "{}", outcome(&answer));
        result(&answer)
    })
}

/// Returns what the upgrade `answer` reports, whose `Display` is the line
/// the command line prints, such as `ABC is at format 2; nothing to
/// upgrade`.
#[must_use]
pub fn outcome(answer: &StoreUpgradeAnswer) -> UpgradeOutcome {
    if answer.from_format == answer.to_format {
        UpgradeOutcome::Current {
            project: answer.code.clone(),
            format: answer.to_format,
        }
    } else {
        UpgradeOutcome::Upgraded {
            project: answer.code.clone(),
            from: answer.from_format,
            to: answer.to_format,
        }
    }
}

/// Answers `refusal`: a domain refusal as a result with `status:
/// "refused"`, anything else as the JSON-RPC internal error.
fn refused(refusal: Refusal) -> Result<Value, RpcError> {
    match refusal {
        Refusal::Domain(error) => result(&Refused {
            status: RefusedStatus::Refused,
            operation: "store.upgrade".to_owned(),
            errors: vec![error],
        }),
        Refusal::Internal(message) => Err(RpcError::Internal(message)),
    }
}
