//! The budget interlock: past the in-flight token threshold, admission
//! refuses new Runs and live Runs are told to stop.
//!
//! The in-flight tokens are the scheduler's tally of the live worker Runs'
//! usage readings. While the tally is past `budget.inflight_tokens`,
//! admission holds every waiting Run, which starts by itself once the live
//! Runs end and the tally falls. A usage reading of a live Run that leaves
//! the tally past the threshold cancels every live Run through its control
//! channel, so each ends CANCELLED with exit class `cancelled`, which is
//! never retried.

use std::fmt;
use std::sync::Arc;

use eawf_model::error::ErrorCode;
use eawf_model::keys::RunKey;
use eawf_model::runtime_ops::RunControl;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, BudgetCrossing, BudgetLevel, Payload, RequestStamp};
use serde_json::json;
use tokio::task::JoinHandle;

use crate::ops::domain::refusal;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::scheduler::queue::user_setting;
use crate::server::Hub;
use crate::worker::supervise::NotSent;

/// The user setting that holds the threshold.
const CEILING_KEY: &str = "budget.inflight_tokens";

/// The operation the hub stamps its cancel as: the one an operator's
/// cancel uses, so the Run's ending reads the same either way.
const CONTROL_OPERATION: &str = "runtime.run.control.request";

/// The actor of the records the interlock writes.
const HUB_ACTOR: &str = "hub";

/// What the refusal of a held Run tells the operator.
const REMEDY: &str = "the Run stays queued and starts once the live Runs end; wait, or raise budget.inflight_tokens in the user file";

/// The in-flight tokens beside their threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interlock {
    /// The tokens the live worker Runs have spent.
    pub inflight_tokens: u64,
    /// `budget.inflight_tokens`.
    pub ceiling_tokens: u64,
}

impl Interlock {
    /// Whether the in-flight tokens passed the threshold; tokens at the
    /// threshold have not.
    pub(crate) const fn past(&self) -> bool {
        self.inflight_tokens > self.ceiling_tokens
    }
}

impl fmt::Display for Interlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "run_admission_refused: in-flight tokens {}, budget.inflight_tokens {}",
            self.inflight_tokens, self.ceiling_tokens
        )
    }
}

/// Reads `budget.inflight_tokens` from `hub`'s user file beside the
/// scheduler's in-flight tally.
///
/// # Errors
///
/// Returns the message of a user setting that cannot be read, and of a
/// live Run's `run` stream that cannot be read.
pub(crate) async fn read(hub: &Hub) -> Result<Interlock, String> {
    let ceiling_tokens = user_setting::<u64>(&hub.workers.user_config, CEILING_KEY)?;
    let (inflight_tokens, _) = hub
        .scheduler
        .inflight()
        .await
        .map_err(|error| error.to_string())?;
    Ok(Interlock {
        inflight_tokens,
        ceiling_tokens,
    })
}

/// Returns whether admission holds every waiting Run now: the in-flight
/// tokens are past the threshold, or cannot be read, so spend never passes
/// the threshold unseen.
pub(crate) async fn holds(hub: &Hub) -> bool {
    match read(hub).await {
        Ok(interlock) => interlock.past(),
        Err(error) => {
            tracing::warn!(%error, "admission is held: the in-flight tokens cannot be read");
            true
        }
    }
}

/// Refuses the dispatch of the Run `run` of `state`, which admission holds
/// for the budget, and writes one `budget.crossing` row naming it with the
/// interlock read again.
///
/// Returns the `run_admission_refused` refusal naming the in-flight tokens
/// and the threshold, or why they cannot be read.
pub(crate) async fn refuse(hub: &Hub, state: &RepoState, run: &RunKey) -> Refusal {
    let message = match read(hub).await {
        Ok(interlock) => {
            cross(state, run, interlock).await;
            interlock.to_string()
        }
        Err(error) => {
            format!("run_admission_refused: the in-flight tokens cannot be read: {error}")
        }
    };
    refusal(
        ErrorCode::RunAdmissionRefused,
        run.as_str(),
        message,
        REMEDY,
    )
}

/// Watches the usage readings of the live Run `run` of `state` on its
/// repository's bus, and trips the interlock at the first that leaves the
/// in-flight tokens past the threshold. The subscription opens before this
/// returns, so no reading written after the call is missed.
///
/// Returns the watching task, which the caller aborts once the Run ends.
pub(crate) fn watch(hub: &Arc<Hub>, state: &Arc<RepoState>, run: RunKey) -> JoinHandle<()> {
    let subscribed = state.bus().subscribe(None);
    let hub = Arc::clone(hub);
    let state = Arc::clone(state);
    tokio::spawn(async move {
        // A subscription with no cursor has no backlog to refuse.
        let Ok((_, mut events)) = subscribed else {
            return;
        };
        while let Some(event) = events.next().await {
            let Payload::Inline(Body::Usage(usage)) = &event.record.payload else {
                continue;
            };
            if usage.run != run {
                continue;
            }
            match read(&hub).await {
                Ok(interlock) if interlock.past() => {
                    trip(&hub, &state, &run, interlock).await;
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(run = run.as_str(), %error, "the budget interlock cannot read the in-flight tokens");
                }
            }
        }
        tracing::warn!(
            run = run.as_str(),
            "the budget watch ended: the repository's bus dropped it"
        );
    })
}

/// Writes one `budget.crossing` row naming `run` of `state`, whose reading
/// passed the threshold, and cancels every live Run, each on its own task,
/// as a cancel waits for its Run's end.
async fn trip(hub: &Arc<Hub>, state: &RepoState, run: &RunKey, interlock: Interlock) {
    cross(state, run, interlock).await;
    for (state, live) in hub.scheduler.live() {
        let hub = Arc::clone(hub);
        tokio::spawn(async move { stop(&hub, &state, &live).await });
    }
}

/// Cancels the live Run `run` of `state` under the idempotency key
/// `budget:<run>`, so a second trip replays the first cancel.
async fn stop(hub: &Hub, state: &RepoState, run: &RunKey) {
    let stamp = match RequestStamp::new(
        CONTROL_OPERATION,
        &format!("budget:{run}"),
        &json!({"run": run.as_str(), "control": "cancel"}),
    ) {
        Ok(stamp) => stamp,
        Err(error) => {
            tracing::error!(run = run.as_str(), %error, "the budget cancel was not stamped");
            return;
        }
    };
    let sent = hub
        .workers
        .control(run, state.project(), &stamp, RunControl::Cancel)
        .await;
    // A Run that ended meanwhile needs no stop.
    if let Err(NotSent::Conflict) = sent {
        tracing::error!(
            run = run.as_str(),
            "the budget cancel's idempotency key sent another control"
        );
    }
}

/// Writes the `budget.crossing` row of `run` of `state` with `interlock`'s
/// reading; a store failure is logged, as the interlock acts either way.
async fn cross(state: &RepoState, run: &RunKey, interlock: Interlock) {
    let written = match state.submit(NewRecord {
        actor: HUB_ACTOR.to_owned(),
        body: Body::BudgetCrossing(BudgetCrossing {
            run: run.clone(),
            level: BudgetLevel::Exhausted,
            cap: interlock.ceiling_tokens,
            spent: interlock.inflight_tokens,
        }),
    }) {
        Ok(acknowledgement) => acknowledgement.await.map(drop),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(run = run.as_str(), %error, "the budget.crossing row was not written");
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::time::Duration;

    use eawf_store::log::NewRecord;
    use eawf_store::record::{Body, Usage, UsageQuality, UsageSource};
    use serde_json::Value;

    use super::{Interlock, holds};
    use crate::repo_state::RepoState;
    use crate::resolve::repo_for;
    use crate::scheduler::queue::testing::{
        Fixture, SUBSCRIPTION, TestResult, WAIT, runs_with, task,
    };

    /// Memory enough for every Run of a test.
    const PLENTY_MB: u64 = 64 * 1024;

    /// The user layer with `budget.inflight_tokens` at `ceiling`.
    fn layer(ceiling: u64) -> String {
        format!("{SUBSCRIPTION}[budget]\ninflight_tokens = {ceiling}\n")
    }

    async fn state(fixture: &Fixture) -> Result<Arc<RepoState>, Box<dyn Error>> {
        Ok(repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?)
    }

    /// Writes one cumulative usage reading of `input` input tokens and one
    /// output token for `run`.
    async fn spend(state: &RepoState, run: &str, input: u64) -> TestResult {
        state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::Usage(Usage {
                    run: run.parse()?,
                    lane: "0".to_owned(),
                    model: "claude-opus-5-5".to_owned(),
                    input_tokens: input,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_write_5m_tokens: 0,
                    cache_write_1h_tokens: 0,
                    cache_write_unclassed_tokens: 0,
                    reasoning_tokens: 0,
                    usage_source: UsageSource::ProviderReceipt,
                    is_cumulative: true,
                    quality: UsageQuality::Measured,
                }),
            })?
            .await?;
        Ok(())
    }

    /// Dispatches the Tasks 1 to `count` and waits until each Run's worker
    /// said hello.
    async fn live_runs(fixture: &Fixture, count: usize) -> Result<Vec<String>, Box<dyn Error>> {
        let mut runs = Vec::new();
        for number in 1..=count {
            let answer = fixture.dispatch(&task(number)).await?;
            let run = answer["run"].as_str().ok_or(format!("no Run: {answer}"))?;
            runs.push(run.to_owned());
        }
        await_hellos(fixture, count).await?;
        Ok(runs)
    }

    /// Waits until `count` workers said hello.
    async fn await_hellos(fixture: &Fixture, count: usize) -> TestResult {
        let deadline = tokio::time::Instant::now() + WAIT;
        while fixture
            .of("run.phase")?
            .iter()
            .filter(|phase| phase["phase"] == "hello")
            .count()
            < count
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the workers did not start"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// The records of `kind` naming `run`.
    fn of_run(fixture: &Fixture, kind: &str, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        Ok(fixture
            .of(kind)?
            .into_iter()
            .filter(|record| record["run"] == run)
            .collect())
    }

    #[test]
    fn interlock_is_past_only_above_the_threshold() {
        let at = |inflight_tokens, ceiling_tokens| Interlock {
            inflight_tokens,
            ceiling_tokens,
        };
        assert!(!at(0, 0).past());
        assert!(!at(1000, 1000).past());
        assert!(at(1001, 1000).past());
        assert!(!at(999, 1000).past());
        assert!(!at(u64::MAX, u64::MAX).past());
        assert!(at(u64::MAX, u64::MAX - 1).past());
    }

    #[test]
    fn the_refusal_names_the_inflight_tokens_and_the_threshold() {
        let interlock = Interlock {
            inflight_tokens: 4_000_001,
            ceiling_tokens: 4_000_000,
        };
        assert_eq!(
            interlock.to_string(),
            "run_admission_refused: in-flight tokens 4000001, budget.inflight_tokens 4000000"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn holds_admission_when_the_threshold_cannot_be_read() -> TestResult {
        let fixture = Fixture::new("report", &layer(1000), 1, PLENTY_MB).await?;
        assert!(!holds(&fixture.hub).await, "nothing in flight");
        std::fs::write(
            &fixture.hub.workers.user_config,
            format!("{SUBSCRIPTION}[budget]\ninflight_tokens = \"many\"\n"),
        )?;
        assert!(holds(&fixture.hub).await, "an unread threshold holds");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn budget_interlock_refuses_new_run_before_launch() -> TestResult {
        // One Run at a time, and too little memory for the first at first.
        let layer = format!("{SUBSCRIPTION}[hub]\nmax_runs = 1\n[budget]\ninflight_tokens = 500\n");
        let fixture = Fixture::new("sleep", &layer, 3, 1024).await?;
        let first = fixture.dispatch(&task(1)).await?;
        let first = first["errors"][0]["entity_ref"]
            .as_str()
            .ok_or(format!("the first Run is not held for memory: {first}"))?
            .to_owned();
        // Spent while queued, the first Run's 801 tokens count once it is
        // live, though no reading of its own crosses the threshold then.
        spend(&*state(&fixture).await?, &first, 800).await?;
        fixture.set_memory_mb(PLENTY_MB);
        let second = fixture.dispatch(&task(2)).await?;
        assert_eq!(second["run"], "RUN-00000002", "{second}");
        await_hellos(&fixture, 1).await?;
        assert!(fixture.of("budget.crossing")?.is_empty());

        let answer = fixture.dispatch(&task(3)).await?;
        assert_eq!(answer["status"], "refused", "{answer}");
        let error = &answer["errors"][0];
        assert_eq!(error["code"], "run_admission_refused", "{answer}");
        assert_eq!(
            error["message"],
            "run_admission_refused: in-flight tokens 801, budget.inflight_tokens 500"
        );
        let held = error["entity_ref"].as_str().ok_or("no Run named")?;
        assert_eq!(held, "RUN-00000003");
        let crossings = fixture.of("budget.crossing")?;
        assert_eq!(crossings.len(), 1, "{crossings:?}");
        assert_eq!(crossings[0]["run"], held);
        assert_eq!(crossings[0]["level"], "exhausted");
        assert_eq!(crossings[0]["cap"], 500);
        assert_eq!(crossings[0]["spent"], 801);

        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "RUNNING"), [first.as_str()], "{queue}");
        assert_eq!(
            runs_with(&queue, "QUEUED"),
            ["RUN-00000002", held],
            "{queue}"
        );
        assert_eq!(queue["runs"][1]["waiting"], "budget_interlock", "{queue}");
        assert_eq!(queue["runs"][2]["waiting"], "budget_interlock", "{queue}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(of_run(&fixture, "run.open", held)?.is_empty());
        assert!(of_run(&fixture, "run.phase", held)?.is_empty());
        assert!(!fixture.worktree(&task(3)).exists());
        assert!(!fixture.hub.workers.runs.join(held).exists());
        assert_eq!(
            fixture.of("budget.crossing")?.len(),
            1,
            "one row per refusal"
        );

        // The held Runs start in turn once the live Run ends and the tally
        // falls.
        for (live, next) in [(first.as_str(), "RUN-00000002"), ("RUN-00000002", held)] {
            let cancelled = fixture.cancel(live).await?;
            assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
            let deadline = tokio::time::Instant::now() + WAIT;
            while runs_with(&fixture.queue().await?, "RUNNING") != [next] {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{next} did not start"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let cancelled = fixture.cancel(held).await?;
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn budget_interlock_stops_live_runs_and_retries_none() -> TestResult {
        let fixture = Fixture::new("sleep", &layer(1000), 2, PLENTY_MB).await?;
        let runs = live_runs(&fixture, 2).await?;
        let state = state(&fixture).await?;
        spend(&state, &runs[0], 400).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            fixture.of("budget.crossing")?.is_empty(),
            "401 is under 1000"
        );
        // 401 + 701 passes the threshold of 1000.
        spend(&state, &runs[1], 700).await?;

        let deadline = tokio::time::Instant::now() + WAIT;
        let ended = loop {
            let ended: Vec<Value> = fixture
                .of("run.status")?
                .into_iter()
                .filter(|status| status["status"] == "CANCELLED")
                .collect();
            if ended.len() == runs.len() {
                break ended;
            }
            assert!(tokio::time::Instant::now() < deadline, "{ended:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        for run in &runs {
            let ending = ended
                .iter()
                .find(|status| status["run"] == run.as_str())
                .ok_or(format!("{run} did not end CANCELLED"))?;
            assert_eq!(ending["exit_class"], "cancelled", "{ending}");
            assert_eq!(
                ending["request"]["idempotency_key"],
                format!("budget:{run}"),
                "{ending}"
            );
        }
        let crossings = fixture.of("budget.crossing")?;
        assert_eq!(crossings.len(), 1, "{crossings:?}");
        assert_eq!(crossings[0]["run"], runs[1].as_str());
        assert_eq!(crossings[0]["cap"], 1000);
        assert_eq!(crossings[0]["spent"], 1102);

        // No retry Run opens, and the queue is left empty.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let opened = fixture.of("run.open")?;
        assert_eq!(opened.len(), runs.len(), "{opened:?}");
        assert!(
            opened.iter().all(|open| open["retry_of"].is_null()),
            "{opened:?}"
        );
        let queue = fixture.queue().await?;
        assert_eq!(queue["runs"], serde_json::json!([]), "{queue}");
        Ok(())
    }
}
