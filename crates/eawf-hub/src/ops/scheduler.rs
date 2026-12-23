//! The scheduler reads: the admission queue and the spend ceiling.
//!
//! `runtime.dispatch.queue.read` lists one repository's waiting and live
//! worker Runs beside the hub's admission reading. `runtime.spend.ceiling.read`
//! answers the budget interlock's ceiling beside the tokens the live Runs
//! of every repository have spent.

use std::sync::Arc;

use eawf_model::error::ErrorCode;
use eawf_model::runtime_ops::{
    CeilingReadParams, CostCeilingView, DispatchQueueRead, DispatchQueueView,
};

use super::domain::refused;
use super::{Call, Method, Reply, params, result};
use crate::registry::{self, Refusal};
use crate::resolve::repo_for;
use crate::scheduler::queue::user_setting;
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: QUEUE,
        handler: queue,
    },
    Method {
        name: CEILING,
        handler: ceiling,
    },
];

/// The admission queue read.
const QUEUE: &str = "runtime.dispatch.queue.read";

/// The spend ceiling read.
const CEILING: &str = "runtime.spend.ceiling.read";

fn queue(call: Call) -> Reply {
    Box::pin(async move {
        let request: DispatchQueueRead = params(call.params)?;
        match queued(&call.hub, request).await {
            Ok(view) => result(&view),
            Err(stop) => refused(QUEUE, stop),
        }
    })
}

fn ceiling(call: Call) -> Reply {
    Box::pin(async move {
        let CeilingReadParams {} = params(call.params)?;
        match spent(&call.hub).await {
            Ok(view) => result(&view),
            Err(stop) => refused(CEILING, stop),
        }
    })
}

/// Lists the waiting and live worker Runs of the repository `request`
/// names, with the admission reading of the hub.
///
/// # Errors
///
/// Refuses a working directory in no registered repository with the code
/// of the lookup, and a user file whose `hub.max_runs` cannot be read
/// with `schema_validation_failed`; answers [`Refusal::Internal`] when
/// the clock cannot be read.
async fn queued(hub: &Arc<Hub>, request: DispatchQueueRead) -> Result<DispatchQueueView, Refusal> {
    let state = repo_for(hub, &request.cwd).await?;
    let admission = hub
        .scheduler
        .reading(&hub.workers.user_config)
        .map_err(unreadable)?;
    Ok(DispatchQueueView {
        runs: hub.scheduler.runs_of(state.project()),
        admission,
        read_at: registry::now()?,
    })
}

/// Answers `budget.inflight_tokens` beside the tokens the live worker
/// Runs have spent.
///
/// # Errors
///
/// Refuses a user file whose `budget.inflight_tokens` cannot be read with
/// `schema_validation_failed`, and a live Run's `run` stream that cannot
/// be read with the store's code; answers [`Refusal::Internal`] when the
/// clock cannot be read.
async fn spent(hub: &Arc<Hub>) -> Result<CostCeilingView, Refusal> {
    let ceiling_tokens = user_setting::<u64>(&hub.workers.user_config, "budget.inflight_tokens")
        .map_err(unreadable)?;
    let (inflight_tokens, live_runs) = hub.scheduler.inflight().await.map_err(|error| {
        Refusal::new(
            error.code(),
            error.to_string(),
            "retry, and run eawf doctor if it fails again",
        )
    })?;
    Ok(CostCeilingView {
        ceiling_tokens,
        inflight_tokens,
        live_runs,
        read_at: registry::now()?,
    })
}

/// The refusal of a user setting that cannot be read.
fn unreadable(message: String) -> Refusal {
    Refusal::new(
        ErrorCode::SchemaValidationFailed,
        message,
        "correct the user setting, then read again",
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use eawf_store::log::NewRecord;
    use eawf_store::record::{Body, Usage, UsageQuality, UsageSource};
    use serde_json::{Value, json};

    use crate::jsonrpc::RpcError;
    use crate::resolve::repo_for;
    use crate::scheduler::queue::testing::{
        Fixture, SUBSCRIPTION, TestResult, WAIT, runs_with, task,
    };

    /// Too little memory for any Task Run.
    const SHORT_MB: u64 = 1024;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_read_lists_each_waiting_run_with_its_cause_and_position() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 3, SHORT_MB).await?;
        let empty = fixture.queue().await?;
        assert_eq!(empty["runs"], json!([]), "{empty}");
        for number in 1..=3 {
            fixture.dispatch(&task(number)).await?;
        }

        let queue = fixture.queue().await?;
        let runs = queue["runs"].as_array().ok_or("no runs")?;
        let keys: Vec<&str> = runs.iter().filter_map(|run| run["run"].as_str()).collect();
        // Key order is queue order: the first dispatched waits first.
        assert_eq!(keys, ["RUN-00000001", "RUN-00000002", "RUN-00000003"]);
        for (position, run) in runs.iter().enumerate() {
            assert_eq!(run["task"], task(position + 1), "{run}");
            assert_eq!(run["status"], "QUEUED", "{run}");
            assert_eq!(run["waiting"], "memory", "{run}");
            assert_eq!(run["estimate_mb"], 4096, "{run}");
            assert!(run["queued_at"].is_string(), "{run}");
        }
        assert_eq!(
            queue["admission"],
            json!({
                "max_runs": 4,
                "live_runs": 0,
                "available_mb": SHORT_MB,
                "reserve_mb": 2048,
                "reviewer_slot_mb": 768,
            })
        );
        assert!(queue["read_at"].is_string(), "{queue}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queue_read_refuses_a_relative_cwd_and_an_unknown_field() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 0, SHORT_MB).await?;
        let relative = fixture
            .hub
            .dispatch
            .call(
                "runtime.dispatch.queue.read",
                crate::ops::Call {
                    hub: std::sync::Arc::clone(&fixture.hub),
                    params: json!({"cwd": "ABC"}),
                },
            )
            .await?;
        assert_eq!(relative["status"], "refused", "{relative}");
        assert_eq!(
            relative["errors"][0]["code"], "schema_validation_failed",
            "{relative}"
        );
        let unknown = fixture
            .call("runtime.dispatch.queue.read", json!({"repo": "ABC"}))
            .await;
        let error = unknown.err().ok_or("an unknown field was accepted")?;
        assert!(
            matches!(
                error.downcast_ref::<RpcError>(),
                Some(RpcError::InvalidParams(_))
            ),
            "{error}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ceiling_read_answers_the_configured_ceiling_and_the_inflight_total() -> TestResult {
        let layer = format!("{SUBSCRIPTION}[budget]\ninflight_tokens = 1000000\n");
        let fixture = Fixture::new("sleep", &layer, 1, 64 * 1024).await?;
        let ceiling = |fixture: &Fixture| {
            let hub = std::sync::Arc::clone(&fixture.hub);
            async move {
                hub.dispatch
                    .call(
                        "runtime.spend.ceiling.read",
                        crate::ops::Call {
                            hub: std::sync::Arc::clone(&hub),
                            params: Value::Null,
                        },
                    )
                    .await
            }
        };
        let idle = ceiling(&fixture).await?;
        assert_eq!(idle["ceiling_tokens"], 1_000_000, "{idle}");
        assert_eq!(idle["inflight_tokens"], 0, "{idle}");
        assert_eq!(idle["live_runs"], 0, "{idle}");

        let answer = fixture.dispatch(&task(1)).await?;
        let run = answer["run"].as_str().ok_or(format!("no Run: {answer}"))?;
        let state = repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        for (input, cumulative) in [(100, true), (300, true), (50, false)] {
            let lane = if cumulative { "0" } else { "1" };
            state
                .submit(NewRecord {
                    actor: "hub".to_owned(),
                    body: Body::Usage(Usage {
                        run: run.parse()?,
                        lane: lane.to_owned(),
                        model: "claude-opus-5-5".to_owned(),
                        input_tokens: input,
                        output_tokens: 1,
                        cache_read_tokens: 2,
                        cache_write_5m_tokens: 0,
                        cache_write_1h_tokens: 0,
                        cache_write_unclassed_tokens: 0,
                        reasoning_tokens: 0,
                        usage_source: UsageSource::ProviderReceipt,
                        is_cumulative: cumulative,
                        quality: UsageQuality::Measured,
                    }),
                })?
                .await?;
        }
        let live = ceiling(&fixture).await?;
        // Lane 0's last cumulative reading, 303, and lane 1's 53.
        assert_eq!(live["inflight_tokens"], 356, "{live}");
        assert_eq!(live["live_runs"], 1, "{live}");
        assert!(live["read_at"].is_string(), "{live}");

        let cancelled = fixture.cancel(run).await?;
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let ended = ceiling(&fixture).await?;
            if ended["live_runs"] == 0 {
                assert_eq!(ended["inflight_tokens"], 0, "{ended}");
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{ended}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let queue = fixture.queue().await?;
        assert!(runs_with(&queue, "RUNNING").is_empty(), "{queue}");
        Ok(())
    }
}
