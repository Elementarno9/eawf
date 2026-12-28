//! The conformance operation: certifying a Claude Code version for the
//! `claude -p` driver.

use std::time::Duration;

use eawf_model::error::ErrorCode;
use eawf_model::runtime_ops::{CertificationRequest, CertifiedRuntime};

use super::domain::{refusal, refused};
use super::{Call, Method, Reply, params, result};
use crate::jsonrpc::RpcError;
use crate::registry::{Refusal, now};
use crate::worker::cli::{adapter, certify};

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: OPERATION,
    handler: serve,
}];

/// The operation this module serves.
const OPERATION: &str = "conformance.certify";

/// The folder under the hub home that holds the probe's scratch folder.
const PROBE_DIR: &str = "certify";

/// How long a call waits for the probe before it. With the 25 s its own probe
/// may take, its answer comes within the 30 s the command line waits.
const TURN_WAIT: Duration = Duration::from_secs(4);

/// Serves `conformance.certify`: probes the `claude` on the hub's `PATH`
/// and records the outcome. The key is read and not replayed, as each
/// call is meant to probe the program as it is now. Calls that come
/// together probe one after the other; one that would wait longer than
/// [`TURN_WAIT`] is refused.
fn serve(call: Call) -> Reply {
    Box::pin(async move {
        let CertificationRequest {
            runtime: CertifiedRuntime::ClaudeCode,
            idempotency_key: _,
        } = params(call.params)?;
        let workers = &call.hub.workers;
        let Some(claude) = adapter::resolve(&workers.env) else {
            return refused(
                OPERATION,
                refusal(
                    ErrorCode::DriverNotCertified,
                    "claude-code",
                    "no claude is on the hub's PATH to probe".to_owned(),
                    "install Claude Code on the PATH the hub starts with, then certify again",
                ),
            );
        };
        let Ok(_alone) = tokio::time::timeout(TURN_WAIT, workers.certifying.lock()).await else {
            return refused(
                OPERATION,
                refusal(
                    ErrorCode::Busy,
                    "claude-code",
                    format!("another probe of {} is still running", claude.display()),
                    "certify again once it ended, which takes at most 25 s",
                ),
            );
        };
        let probed_at = now().map_err(|refusal| match refusal {
            Refusal::Internal(message) => RpcError::Internal(message),
            Refusal::Domain(error) => RpcError::Internal(error.message),
        })?;
        let folder = call.hub.registry.identity().hub_home.join(PROBE_DIR);
        let probed = certify::certify(
            &claude,
            &workers.env,
            &workers.operator_home,
            &workers.claude_token,
            &folder,
            &workers.certifications,
            probed_at,
        )
        .await
        .map_err(|error| RpcError::Internal(format!("the probe could not run: {error}")))?;
        result(&probed)
    })
}
