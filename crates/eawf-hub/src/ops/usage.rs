//! The Run usage read, answered from the cache.
//!
//! `runtime.run.usage.read` fills the repository's cache from its run
//! stream, then sums the Run's usage readings there, so a deleted cache
//! gives the same totals once refilled.

use std::sync::Arc;

use eawf_model::error::ErrorCode;
use eawf_model::runtime_ops::{RunUsageReadParams, RunUsageView};
use eawf_model::status::EntityRef;
use eawf_store::error::StoreError;

use super::domain::{refusal, refused};
use super::{Call, Method, Reply, params, result};
use crate::cache::{Cache, CacheError};
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: USAGE_READ,
    handler: usage_read,
}];

/// The Run usage read.
const USAGE_READ: &str = "runtime.run.usage.read";

fn usage_read(call: Call) -> Reply {
    Box::pin(async move {
        let request: RunUsageReadParams = params(call.params)?;
        match read(&call.hub, request).await {
            Ok(view) => result(&view),
            Err(stop) => refused(USAGE_READ, stop),
        }
    })
}

/// Answers the usage totals of the Run `request` names from the cache,
/// filled first from the run stream. The fill runs under the mutation
/// guard, so one fill at a time writes a repository's cache.
///
/// # Errors
///
/// Refuses a Run no record names with `identity_not_found`, and a run
/// stream that cannot be read with its store code; answers
/// [`Refusal::Internal`] when SQLite refuses the cache.
async fn read(hub: &Arc<Hub>, request: RunUsageReadParams) -> Result<RunUsageView, Refusal> {
    let state = repo_for(hub, &request.cwd).await?;
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    let run = request.run;
    if state
        .read(|index| index.status(&EntityRef::Run(run.clone()), runs))
        .is_none()
    {
        return Err(refusal(
            ErrorCode::IdentityNotFound,
            run.as_str(),
            format!("no Run has the key {run}"),
            "run eawf run list to see the Runs",
        ));
    }
    let repo = state.repo().clone();
    let answered = tokio::task::spawn_blocking(move || {
        let mut cache = Cache::open(&repo)?;
        cache.fill(&repo)?;
        cache.usage(&run)
    })
    .await
    .map_err(|error| Refusal::Internal(error.to_string()))?;
    drop(alone);
    answered.map_err(|error| match error {
        CacheError::Store(error) => store_refusal(&state, &error),
        CacheError::Sqlite(_) | CacheError::Io { .. } => Refusal::Internal(error.to_string()),
    })
}

/// The refusal of a run stream of `state` the store could not read.
fn store_refusal(state: &RepoState, error: &StoreError) -> Refusal {
    refusal(
        error.code(),
        &state.project().to_string(),
        error.to_string(),
        "nothing was written; retry, and run eawf doctor if it fails again",
    )
}
