//! The hub control operations: drain and shutdown. Both close the hub to
//! new repository requests, commit every writer's queue and stop it, and
//! then the hub exits; the next connection starts it again through the
//! supervisor.

use eawf_model::hub_control::{HubDrainAnswer, HubDrainParams, ShutdownParams, ShutdownResult};
use eawf_model::seal::UtcTimestamp;

use super::{Call, Method, Reply, params, result};
use crate::jsonrpc::RpcError;
use crate::registry::{Refusal, now};

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "daemon.shutdown",
        handler: shutdown,
    },
    Method {
        name: "hub.drain",
        handler: drain,
    },
];

/// Serves `hub.drain`: answers with the number of Runs live when it began
/// once every repository is closed. A live Run holds its repository, so the
/// drain waits for its end, `now` or not.
fn drain(call: Call) -> Reply {
    Box::pin(async move {
        let HubDrainParams { now: _ } = params(call.params)?;
        let live = *call.hub.workers.live_runs().borrow();
        call.hub.repos.drain().await;
        result(&HubDrainAnswer {
            live_runs: u32::try_from(live).unwrap_or(u32::MAX),
            drained_at: Some(timestamp()?),
        })
    })
}

/// Serves `daemon.shutdown`: as `hub.drain`, so every Run has ended when it
/// answers.
fn shutdown(call: Call) -> Reply {
    Box::pin(async move {
        let ShutdownParams { idempotency_key: _ } = params(call.params)?;
        call.hub.repos.drain().await;
        result(&ShutdownResult {
            shutdown_at: timestamp()?,
            drained: true,
        })
    })
}

/// Returns the current time, or the internal error of a clock no
/// timestamp can hold.
fn timestamp() -> Result<UtcTimestamp, RpcError> {
    now().map_err(|refusal| match refusal {
        Refusal::Internal(message) => RpcError::Internal(message),
        Refusal::Domain(error) => RpcError::Internal(error.message),
    })
}
