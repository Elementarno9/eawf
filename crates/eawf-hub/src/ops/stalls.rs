//! Stalled worker Runs, and the stalled Runs read.
//!
//! A live worker Run that has sent no line for its provider's
//! `stall_seconds` is stalled: the supervisor steers it once, and cancels
//! it when it is still silent at its `wall_seconds` after launch, but no
//! sooner than one more `stall_seconds` after the steer. The time it waits
//! for a reviewer Run is no silence, up to a limit. Each of the two steps
//! writes one `run.stall` record of the silence so far.
//! `runtime.run.stalls.read` lists the stalls that stand.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_config::model::Provider;
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::runtime_ops::{RunStall, RunStallsAnswer, RunStallsRead};
use eawf_model::seal::UtcTimestamp;
use eawf_store::log::NewRecord;
use eawf_store::record::{self, Body, UtcMillis};
use tokio::time::Instant;

use super::domain::refused;
use super::{Call, Method, Reply, params, result};
use crate::jail::review::REVIEW_LIMIT;
use crate::registry::{self, Refusal};
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::scheduler::queue::user_setting;
use crate::server::Hub;
use crate::worker::supervise::{HubRun, Start, hub_run};

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: READ,
    handler: read,
}];

/// The stalled Runs read.
const READ: &str = "runtime.run.stalls.read";

/// `providers.<p>.stall_seconds` when the user file cannot be read.
const STALL_SECONDS: u64 = 600;

/// `providers.<p>.wall_seconds` when the user file cannot be read.
const WALL_SECONDS: u64 = 3600;

/// The actor of the `run.stall` records.
const HUB_ACTOR: &str = "hub";

fn read(call: Call) -> Reply {
    Box::pin(async move {
        let request: RunStallsRead = params(call.params)?;
        match stalled(&call.hub, request).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(READ, stop),
        }
    })
}

/// Lists the standing stalls of the repository `request` names.
///
/// # Errors
///
/// Refuses a working directory in no registered repository with the code
/// of the lookup; answers [`Refusal::Internal`] when the clock cannot be
/// read.
async fn stalled(hub: &Arc<Hub>, request: RunStallsRead) -> Result<RunStallsAnswer, Refusal> {
    let state = repo_for(hub, &request.cwd).await?;
    Ok(RunStallsAnswer {
        stalls: hub.scheduler.stalls.of(state.project()),
        read_at: registry::now()?,
    })
}

/// The standing stalls of the hub's live Runs.
#[derive(Debug, Default)]
pub(crate) struct Stalls {
    standing: Mutex<BTreeMap<HubRun, RunStall>>,
}

impl Stalls {
    /// Returns the standing stalls of the repository `project`, in Run
    /// key order.
    pub(crate) fn of(&self, project: &ProjectCode) -> Vec<RunStall> {
        self.lock()
            .iter()
            .filter(|((of, _), _)| of == project.as_str())
            .map(|(_, stall)| stall.clone())
            .collect()
    }

    fn stand(&self, project: &ProjectCode, stall: RunStall) {
        self.lock().insert(hub_run(project, &stall.run), stall);
    }

    fn clear(&self, project: &ProjectCode, run: &RunKey) {
        self.lock().remove(&hub_run(project, run));
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<HubRun, RunStall>> {
        self.standing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a stall's deadline asks the supervisor to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fired {
    /// Send the worker this steer with priority `next`.
    Steer(String),
    /// Cancel the Run: it is past its wall time and left its steer
    /// unanswered for a stall time.
    Cancel,
}

/// The stall clock of one worker attempt, which stands its stall in a
/// [`Stalls`] while it lasts and clears it when the worker is heard again
/// or the attempt ends.
#[derive(Debug)]
pub(crate) struct StallWatch<'a> {
    stalls: &'a Stalls,
    project: ProjectCode,
    run: RunKey,
    task: TaskKey,
    stall: Duration,
    /// The Run's wall time, before which no stall cancels it.
    wall_at: Instant,
    /// When the worker's last line arrived.
    heard_at: Instant,
    /// The same moment on the wall clock, which the records name.
    heard_time: SystemTime,
    /// Since when a request waits for a reviewer Run; `None` when none does.
    review_since: Option<Instant>,
    /// The time spent waiting for reviewer Runs since the last line and
    /// before `review_since`, at most [`REVIEW_LIMIT`].
    reviewed: Duration,
    /// When the standing silence was steered; `None` before that.
    steered_at: Option<Instant>,
}

impl<'a> StallWatch<'a> {
    /// The stall clock of an attempt of `start` in the repository
    /// `project` starting now, standing its stall in `stalls`, with the
    /// stall and wall times of `start`'s provider read from the user file
    /// `user_config`; a file that cannot be read gives the built-in
    /// times.
    pub(crate) fn new(
        stalls: &'a Stalls,
        user_config: &Path,
        start: &Start,
        project: &ProjectCode,
    ) -> Self {
        let provider = match start.route.provider {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        };
        let seconds = |leaf: &str, built_in: u64| {
            user_setting::<u64>(user_config, &format!("providers.{provider}.{leaf}"))
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "the stall policy uses the built-in times");
                    built_in
                })
        };
        Self::with(
            stalls,
            project.clone(),
            (start.run.clone(), start.task.clone()),
            Duration::from_secs(seconds("stall_seconds", STALL_SECONDS)),
            Duration::from_secs(seconds("wall_seconds", WALL_SECONDS)),
        )
    }

    /// The stall clock of the attempt of `run`, working `task` in the
    /// repository `project`, starting now: stalled after `stall` of
    /// silence, and cancelled when still silent `stall` after its steer, but
    /// not before `wall` from now.
    fn with(
        stalls: &'a Stalls,
        project: ProjectCode,
        (run, task): (RunKey, TaskKey),
        stall: Duration,
        wall: Duration,
    ) -> Self {
        let now = Instant::now();
        Self {
            stalls,
            project,
            run,
            task,
            stall,
            wall_at: now + wall,
            heard_at: now,
            heard_time: SystemTime::now(),
            review_since: None,
            reviewed: Duration::ZERO,
            steered_at: None,
        }
    }

    /// When [`StallWatch::fire`] is due: the stall mark of the silence, and
    /// once it was steered, the wall time, but not before the worker had a
    /// stall time to answer the steer. A request that waits for a reviewer
    /// Run now may use up what is left out of the silence.
    pub(crate) fn due(&self) -> Instant {
        if let Some(steered_at) = self.steered_at {
            return self.wall_at.max(steered_at + self.stall);
        }
        let left_out = self.review_since.map_or(self.reviewed, |_| REVIEW_LIMIT);
        self.heard_at + self.stall + left_out
    }

    /// Takes in that the steer [`StallWatch::fire`] asked for was sent or
    /// given up just now: the worker's time to answer it runs from here, as
    /// a full input can hold the steer back.
    pub(crate) fn steer_sent(&mut self) {
        self.steered_at = Some(Instant::now());
    }

    /// Takes in a line of the worker: the silence ends, and so does its
    /// stall.
    pub(crate) fn heard(&mut self) {
        self.heard_at = Instant::now();
        self.heard_time = SystemTime::now();
        self.review_since = self.review_since.map(|_| self.heard_at);
        self.reviewed = Duration::ZERO;
        if self.steered_at.take().is_some() {
            self.stalls.clear(&self.project, &self.run);
        }
    }

    /// Takes in whether any request of the Run is `waiting` for a reviewer
    /// Run now. The worker is silent then for the hub's sake, so that time is
    /// left out of its silence, however many wait at once, but no more than
    /// [`REVIEW_LIMIT`] between two of its lines: a request is no line, and a
    /// silent worker's processes can go on sending them. A silence already
    /// steered runs on to its cancel.
    pub(crate) fn awaits_review(&mut self, waiting: bool) {
        match (waiting, self.review_since) {
            (true, None) if self.steered_at.is_none() => self.review_since = Some(Instant::now()),
            (false, Some(since)) => {
                self.reviewed = REVIEW_LIMIT.min(self.reviewed + since.elapsed());
                self.review_since = None;
            }
            (true | false, _) => {}
        }
    }

    /// Acts at [`StallWatch::due`]: writes the `run.stall` record of the
    /// silence so far into `state`, then stands the stall and steers it
    /// the first time, and cancels it the second. The steer names
    /// `rate_limited_until` when the Run's login is paused for a rate
    /// limit.
    pub(crate) async fn fire(
        &mut self,
        state: &RepoState,
        rate_limited_until: Option<SystemTime>,
    ) -> Fired {
        let now = SystemTime::now();
        let gap = now.duration_since(self.heard_time).unwrap_or_default();
        if let (Some(started_at), Some(ended_at)) = (utc_millis(self.heard_time), utc_millis(now)) {
            let row = record::RunStall {
                run: self.run.clone(),
                started_at,
                ended_at,
                gap_ms: u64::try_from(gap.as_millis()).unwrap_or(u64::MAX),
            };
            let written = match state.submit(NewRecord {
                actor: HUB_ACTOR.to_owned(),
                body: Body::RunStall(row),
            }) {
                Ok(acknowledgement) => acknowledgement.await.map(drop),
                Err(error) => Err(error),
            };
            if let Err(error) = written {
                tracing::error!(run = self.run.as_str(), %error, "the run.stall record was not written");
            }
        }
        if self.steered_at.is_some() {
            return Fired::Cancel;
        }
        self.steered_at = Some(Instant::now());
        if let Some(since) = utc_timestamp(self.heard_time) {
            self.stalls.stand(
                &self.project,
                RunStall {
                    run: self.run.clone(),
                    task: Some(self.task.clone()),
                    since,
                },
            );
        }
        Fired::Steer(match rate_limited_until {
            Some(until) => format!(
                "the provider is rate limited until {}; wait, then continue",
                rfc3339_seconds(until)
            ),
            None => format!(
                "no event for {} s; continue with the Task, then end with your report",
                gap.as_secs()
            ),
        })
    }
}

impl Drop for StallWatch<'_> {
    fn drop(&mut self) {
        self.stalls.clear(&self.project, &self.run);
    }
}

fn rfc3339_seconds(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    eawf_layout::civil::rfc3339_seconds(seconds)
}

/// `time` as a read's second time; `None` before 1970 or past 9999.
fn utc_timestamp(time: SystemTime) -> Option<UtcTimestamp> {
    rfc3339_seconds(time).parse().ok()
}

/// `time` as a record's millisecond time; `None` before 1970 or past
/// 9999.
fn utc_millis(time: SystemTime) -> Option<UtcMillis> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    let text = eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis());
    UtcMillis::try_from(text).ok()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use eawf_model::keys::{RunKey, TaskKey};
    use serde_json::json;
    use tokio::time::Instant;

    use super::{Fired, REVIEW_LIMIT, StallWatch, Stalls};
    use crate::repo_state::RepoState;
    use crate::resolve::repo_for;
    use crate::scheduler::queue::testing::{Fixture, SUBSCRIPTION, TestResult, stop_clock, task};

    /// The stall mark of the watches below.
    const STALL: Duration = Duration::from_millis(100);

    /// The wall time of the watches below.
    const WALL: Duration = Duration::from_millis(300);

    async fn repository(fixture: &Fixture) -> Result<Arc<RepoState>, Box<dyn Error>> {
        repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}").into())
    }

    fn keys() -> Result<(RunKey, TaskKey), Box<dyn Error>> {
        Ok(("RUN-00000001".parse()?, task(1).parse()?))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_run_is_steered_then_cancelled_at_its_wall_time_with_a_run_stall_row_each()
    -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let state = repository(&fixture).await?;
        let stalls = &fixture.hub.scheduler.stalls;
        let mut watch = StallWatch::with(stalls, state.project().clone(), keys()?, STALL, WALL);

        tokio::time::sleep_until(watch.due()).await;
        let steer = watch.fire(&state, None).await;
        assert!(
            matches!(&steer, Fired::Steer(text) if text.starts_with("no event for 0 s")),
            "{steer:?}"
        );
        let read = fixture.call("runtime.run.stalls.read", json!({})).await?;
        assert_eq!(read["stalls"].as_array().map(Vec::len), Some(1), "{read}");
        assert_eq!(read["stalls"][0]["run"], "RUN-00000001", "{read}");
        assert_eq!(read["stalls"][0]["task"], task(1), "{read}");
        assert!(read["stalls"][0]["since"].is_string(), "{read}");
        assert!(read["read_at"].is_string(), "{read}");

        tokio::time::sleep_until(watch.due()).await;
        assert_eq!(watch.fire(&state, None).await, Fired::Cancel);
        let rows = fixture.of("run.stall")?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for row in &rows {
            assert_eq!(row["run"], "RUN-00000001");
            assert_eq!(row["started_at"], rows[0]["started_at"], "{rows:?}");
        }
        let gap = |row: &serde_json::Value| row["gap_ms"].as_u64().unwrap_or(0);
        assert!(gap(&rows[0]) >= 100, "{rows:?}");
        assert!(
            gap(&rows[1]) >= 300 && gap(&rows[1]) >= gap(&rows[0]),
            "{rows:?}"
        );

        drop(watch);
        let read = fixture.call("runtime.run.stalls.read", json!({})).await?;
        assert_eq!(read["stalls"], json!([]), "{read}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_line_ends_the_stall_and_moves_the_mark() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let state = repository(&fixture).await?;
        let stalls = &fixture.hub.scheduler.stalls;
        let mut watch = StallWatch::with(stalls, state.project().clone(), keys()?, STALL, WALL);
        let first = watch.due();
        tokio::time::sleep_until(first).await;
        assert!(matches!(watch.fire(&state, None).await, Fired::Steer(_)));
        assert_eq!(stalls.of(state.project()).len(), 1);

        watch.heard();
        assert!(stalls.of(state.project()).is_empty());
        assert!(watch.due() > first, "the mark moves past the line");
        // Heard again, the next deadline is a steer, not the cancel.
        tokio::time::sleep_until(watch.due()).await;
        assert!(matches!(watch.fire(&state, None).await, Fired::Steer(_)));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_gives_a_waiting_request_its_whole_time_again() -> TestResult {
        let stalls = Stalls::default();
        let mut watch = StallWatch::with(&stalls, "ABC".parse()?, keys()?, STALL, WALL);
        watch.awaits_review(true);
        tokio::time::advance(Duration::from_secs(200)).await;
        watch.heard();
        let heard = Instant::now();
        assert_eq!(watch.due(), heard + STALL + REVIEW_LIMIT);
        tokio::time::advance(Duration::from_secs(200)).await;
        watch.awaits_review(false);
        assert_eq!(watch.due(), heard + STALL + Duration::from_secs(200));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn two_waits_in_one_silence_are_left_out_for_the_review_limit_in_total() -> TestResult {
        let stalls = Stalls::default();
        let mut watch = StallWatch::with(&stalls, "ABC".parse()?, keys()?, STALL, WALL);
        let heard = Instant::now();
        for _ in 0..2 {
            watch.awaits_review(true);
            tokio::time::advance(Duration::from_secs(200)).await;
            watch.awaits_review(false);
            tokio::time::advance(Duration::from_secs(10)).await;
        }
        assert_eq!(watch.due(), heard + STALL + REVIEW_LIMIT);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_steered_silence_keeps_its_wall_time_when_a_request_waits() -> TestResult {
        let stalls = Stalls::default();
        let mut watch = StallWatch::with(&stalls, "ABC".parse()?, keys()?, STALL, WALL);
        let launched = Instant::now();
        tokio::time::advance(STALL).await;
        watch.steer_sent();
        watch.awaits_review(true);
        assert_eq!(watch.due(), launched + WALL);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn steer_names_the_end_of_a_rate_limit() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let state = repository(&fixture).await?;
        let stalls = Stalls::default();
        let mut watch = StallWatch::with(&stalls, state.project().clone(), keys()?, STALL, WALL);
        let until = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        tokio::time::sleep_until(watch.due()).await;
        assert_eq!(
            watch.fire(&state, Some(until)).await,
            Fired::Steer(
                "the provider is rate limited until 2027-01-15T08:00:00Z; wait, then continue"
                    .to_owned()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn run_reminded_after_its_wall_time_has_one_more_stall_time_each_time() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let state = repository(&fixture).await?;
        let stalls = Stalls::default();
        let _still = stop_clock();
        let mut watch = StallWatch::with(&stalls, state.project().clone(), keys()?, STALL, STALL);
        for _ in 0..2 {
            tokio::time::advance(STALL).await;
            assert!(matches!(watch.fire(&state, None).await, Fired::Steer(_)));
            assert_eq!(watch.due(), Instant::now() + STALL);
            watch.heard();
        }
        tokio::time::advance(STALL).await;
        assert!(matches!(watch.fire(&state, None).await, Fired::Steer(_)));
        tokio::time::advance(STALL).await;
        assert_eq!(watch.fire(&state, None).await, Fired::Cancel);
        Ok(())
    }

    #[tokio::test]
    async fn run_reminded_just_before_its_wall_time_is_cancelled_a_stall_time_later() -> TestResult
    {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let state = repository(&fixture).await?;
        let stalls = Stalls::default();
        let _still = stop_clock();
        let wall = STALL + Duration::from_millis(1);
        let mut watch = StallWatch::with(&stalls, state.project().clone(), keys()?, STALL, wall);
        let reminded = watch.due();
        tokio::time::advance(STALL).await;
        assert!(matches!(watch.fire(&state, None).await, Fired::Steer(_)));
        assert_eq!(watch.due(), reminded + STALL);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalls_read_lists_none_and_refuses_bad_params() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, u64::MAX >> 20).await?;
        let read = fixture.call("runtime.run.stalls.read", json!({})).await?;
        assert_eq!(read["stalls"], json!([]), "{read}");
        let unknown = fixture
            .call("runtime.run.stalls.read", json!({"run": "RUN-00000001"}))
            .await;
        assert!(unknown.is_err(), "{unknown:?}");
        Ok(())
    }
}
