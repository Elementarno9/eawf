//! The `daemon` operations: liveness and the protocol version.

use eawf_model::protocol::{HubState, PROTOCOL, PingParams, PingResult};

use super::{Call, Method, Reply, params, result};

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "daemon.ping",
    handler: ping,
}];

/// Answers the protocol version and the readiness: recovering while a
/// repository's recovery, or the drop of its idle writer, runs; ready
/// otherwise, a hub with no repository loaded included.
fn ping(call: Call) -> Reply {
    Box::pin(async move {
        let PingParams {} = params(call.params)?;
        let recovering = call
            .hub
            .repos
            .loaded()
            .iter()
            .any(|(_, phase)| *phase == crate::repo_state::Phase::Recovering);
        result(&PingResult {
            protocol: PROTOCOL.to_owned(),
            state: if recovering {
                HubState::Recovering
            } else {
                HubState::Ready
            },
            executable: crate::boot::executable().cloned(),
        })
    })
}
