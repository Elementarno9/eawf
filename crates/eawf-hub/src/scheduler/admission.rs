//! Admitting a Run by the budget interlock, the free memory and the Run
//! limit.
//!
//! A Run is admitted while the budget interlock does not hold admission,
//! fewer than `hub.max_runs` worker Runs are live
//! and the available memory, less a reserve kept free of Runs and less
//! the reviewer slot, covers the Run's estimate. The reviewer slot is
//! held out of the pool every other Run sees, so a Task Run never draws
//! on it. A reviewer Run takes that slot alone, whatever the pool holds, and
//! waits while another one has it. A Run admission refuses is not dropped: the queue keeps it and
//! asks again.

use std::fmt;

use eawf_jail::activity::Activity;
use eawf_model::runtime_ops::{AdmissionReading, AdmissionWait};

/// The memory kept free of Runs, in MB.
pub const RESERVE_MB: u64 = 2048;

/// The memory of the one reviewer slot, in MB, kept out of the pool.
pub const REVIEWER_SLOT_MB: u64 = 768;

/// The estimate of a Run that builds and tests: the jail's default memory
/// cap of 4 GiB.
const BUILD_ESTIMATE_MB: u64 = 4096;

/// The estimate of a Run of any other activity.
const OTHER_ESTIMATE_MB: u64 = 768;

/// Returns the memory admission reserves for a Run of `activity`, in MB.
#[must_use]
pub const fn estimate_mb(activity: Activity) -> u64 {
    match activity {
        Activity::Implement | Activity::Test => BUILD_ESTIMATE_MB,
        Activity::Research
        | Activity::Plan
        | Activity::Design
        | Activity::Review
        | Activity::Integrate
        | Activity::Commit
        | Activity::Release
        | Activity::Deploy
        | Activity::Operate
        | Activity::None => OTHER_ESTIMATE_MB,
    }
}

/// Decides one Run with the estimate `estimate_mb` on `reading`, of which
/// `taken_mb` went to Runs admitted shortly before it: the reading does
/// not see a Run's memory until its process has grown.
/// `held` is whether the budget interlock holds admission.
///
/// # Errors
///
/// Returns [`AdmissionWait::BudgetInterlock`] while `held`, whatever the
/// reading; [`AdmissionWait::MaxRuns`] while `hub.max_runs` Runs are live;
/// and [`AdmissionWait::Memory`] when the pool is below the estimate or
/// the platform gave no reading.
pub fn decide(
    reading: &AdmissionReading,
    held: bool,
    taken_mb: u64,
    estimate_mb: u64,
) -> Result<(), AdmissionWait> {
    if held {
        return Err(AdmissionWait::BudgetInterlock);
    }
    if reading.live_runs >= reading.max_runs {
        return Err(AdmissionWait::MaxRuns);
    }
    let held = reading
        .reserve_mb
        .saturating_add(reading.reviewer_slot_mb)
        .saturating_add(taken_mb);
    let pool = reading
        .available_mb
        .map(|available| available.saturating_sub(held));
    match pool {
        Some(pool) if pool >= estimate_mb => Ok(()),
        Some(_) | None => Err(AdmissionWait::Memory),
    }
}

/// Decides one reviewer Run, which takes the reviewer slot and nothing of
/// the pool. `held` is whether the budget interlock holds admission, and
/// `taken` whether a live reviewer Run has the slot.
///
/// # Errors
///
/// Returns [`AdmissionWait::BudgetInterlock`] while `held` and
/// [`AdmissionWait::ReviewerSlot`] while the slot is `taken`.
pub const fn decide_reviewer(held: bool, taken: bool) -> Result<(), AdmissionWait> {
    if held {
        return Err(AdmissionWait::BudgetInterlock);
    }
    if taken {
        return Err(AdmissionWait::ReviewerSlot);
    }
    Ok(())
}

/// The memory refusal of one Run, rendered as the operator reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryShort {
    /// The available memory, in MB; `None` without a reading.
    pub available_mb: Option<u64>,
    /// The estimates of the Runs admitted within the last minute, in MB,
    /// which the reading may not show yet.
    pub taken_mb: u64,
    /// The Run's estimate, in MB.
    pub estimate_mb: u64,
    /// The Run's activity, which sets the estimate.
    pub activity: Activity,
}

impl fmt::Display for MemoryShort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("run_admission_refused: available ")?;
        match self.available_mb {
            Some(available) => write!(f, "{available} MB")?,
            None => f.write_str("unknown")?,
        }
        write!(
            f,
            ", reserve {RESERVE_MB} MB, reviewer slot {REVIEWER_SLOT_MB} MB, "
        )?;
        if self.taken_mb > 0 {
            write!(f, "just admitted Runs {} MB, ", self.taken_mb)?;
        }
        write!(
            f,
            "estimate {} MB ({})",
            self.estimate_mb,
            activity_name(self.activity)
        )
    }
}

/// The activity's name as the Run contract spells it.
const fn activity_name(activity: Activity) -> &'static str {
    match activity {
        Activity::Research => "research",
        Activity::Plan => "plan",
        Activity::Design => "design",
        Activity::Implement => "implement",
        Activity::Test => "test",
        Activity::Review => "review",
        Activity::Integrate => "integrate",
        Activity::Commit => "commit",
        Activity::Release => "release",
        Activity::Deploy => "deploy",
        Activity::Operate => "operate",
        Activity::None => "none",
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::time::Duration;

    use eawf_jail::activity::Activity;
    use eawf_model::runtime_ops::{AdmissionReading, AdmissionWait};
    use serde_json::Value;

    use super::{MemoryShort, RESERVE_MB, REVIEWER_SLOT_MB, decide, estimate_mb};
    use crate::scheduler::queue::testing::{
        Fixture, SUBSCRIPTION, TestResult, WAIT, runs_with, stop_clock, task,
    };
    use crate::scheduler::queue::{NOTICE_AFTER, RETRY_EVERY};

    /// The least memory that admits one Task Run: the reserve, the reviewer
    /// slot and the 4 GiB build estimate.
    const FLOOR_MB: u64 = RESERVE_MB + REVIEWER_SLOT_MB + 4096;

    fn reading(available_mb: Option<u64>, live_runs: u32, max_runs: u32) -> AdmissionReading {
        AdmissionReading {
            max_runs,
            live_runs,
            available_mb,
            reserve_mb: RESERVE_MB,
            reviewer_slot_mb: REVIEWER_SLOT_MB,
        }
    }

    /// The refusal codes of a refused answer.
    fn codes(answer: &Value) -> Vec<&str> {
        answer["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|error| error["code"].as_str())
            .collect()
    }

    /// Waits on a paused clock, without moving it, until `ready` holds:
    /// the store's writer is a thread of its own, so its records land in
    /// real time while the hub's tasks run between the polls. Only the test
    /// runner's limit ends the wait, as a loaded machine takes any time.
    async fn settled(mut ready: impl FnMut() -> Result<bool, Box<dyn Error>>) -> TestResult {
        while !ready()? {
            std::thread::sleep(Duration::from_millis(10));
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    #[test]
    fn decide_admits_at_the_floor_and_refuses_one_mb_below() {
        assert_eq!(
            decide(&reading(Some(FLOOR_MB), 0, 4), false, 0, 4096),
            Ok(())
        );
        assert_eq!(
            decide(&reading(Some(FLOOR_MB - 1), 0, 4), false, 0, 4096),
            Err(AdmissionWait::Memory)
        );
        assert_eq!(
            decide(&reading(Some(0), 0, 4), false, 0, 768),
            Err(AdmissionWait::Memory)
        );
    }

    #[test]
    fn decide_waits_on_max_runs_first_and_on_a_missing_reading() {
        assert_eq!(
            decide(&reading(Some(u64::MAX), 4, 4), false, 0, 768),
            Err(AdmissionWait::MaxRuns)
        );
        assert_eq!(
            decide(&reading(Some(u64::MAX), 3, 4), false, 0, 768),
            Ok(())
        );
        assert_eq!(
            decide(&reading(Some(0), 1, 1), false, 0, 768),
            Err(AdmissionWait::MaxRuns)
        );
        assert_eq!(
            decide(&reading(None, 0, 4), false, 0, 768),
            Err(AdmissionWait::Memory)
        );
    }

    #[test]
    fn decide_counts_the_memory_admitted_earlier_on_the_same_reading() {
        let two = reading(Some(FLOOR_MB + 4096), 0, 4);
        assert_eq!(decide(&two, false, 4096, 4096), Ok(()));
        assert_eq!(decide(&two, false, 4097, 4096), Err(AdmissionWait::Memory));
        assert_eq!(
            decide(&reading(Some(1), 0, 4), false, u64::MAX, 768),
            Err(AdmissionWait::Memory)
        );
    }

    #[test]
    fn decide_waits_on_the_budget_interlock_before_any_reading() {
        assert_eq!(
            decide(&reading(Some(u64::MAX), 0, 4), true, 0, 768),
            Err(AdmissionWait::BudgetInterlock)
        );
        assert_eq!(
            decide(&reading(Some(0), 4, 4), true, 0, 4096),
            Err(AdmissionWait::BudgetInterlock)
        );
        assert_eq!(
            decide(&reading(None, 0, 1), true, u64::MAX, 768),
            Err(AdmissionWait::BudgetInterlock)
        );
    }

    #[test]
    fn estimates_follow_the_activity() {
        assert_eq!(estimate_mb(Activity::Implement), 4096);
        assert_eq!(estimate_mb(Activity::Test), 4096);
        assert_eq!(estimate_mb(Activity::Research), 768);
        assert_eq!(estimate_mb(Activity::Review), 768);
        assert_eq!(estimate_mb(Activity::None), 768);
    }

    #[test]
    fn the_refusal_names_the_reading_and_the_estimate() {
        let short = MemoryShort {
            available_mb: Some(6911),
            taken_mb: 0,
            estimate_mb: 4096,
            activity: Activity::Implement,
        };
        assert_eq!(
            short.to_string(),
            "run_admission_refused: available 6911 MB, reserve 2048 MB, reviewer slot 768 MB, estimate 4096 MB (implement)"
        );
        let taken = MemoryShort {
            available_mb: Some(6912),
            taken_mb: 768,
            ..short
        };
        assert_eq!(
            taken.to_string(),
            "run_admission_refused: available 6912 MB, reserve 2048 MB, reviewer slot 768 MB, just admitted Runs 768 MB, estimate 4096 MB (implement)"
        );
        let unread = MemoryShort {
            available_mb: None,
            taken_mb: 0,
            estimate_mb: 768,
            activity: Activity::Research,
        };
        assert!(
            unread.to_string().contains("available unknown,"),
            "{unread}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_below_reserve_and_starts_no_process() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, FLOOR_MB - 1).await?;
        let answer = fixture.dispatch(&task(1)).await?;

        assert_eq!(answer["status"], "refused", "{answer}");
        assert_eq!(codes(&answer), ["run_admission_refused"], "{answer}");
        let error = &answer["errors"][0];
        assert_eq!(
            error["message"],
            "run_admission_refused: available 6911 MB, reserve 2048 MB, reviewer slot 768 MB, estimate 4096 MB (implement)"
        );
        let run = error["entity_ref"].as_str().ok_or("no Run named")?;
        assert_eq!(run, "RUN-00000001");
        // The Run stays queued: no launch record, no worktree, no worker.
        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "QUEUED"), [run], "{queue}");
        assert_eq!(queue["runs"][0]["waiting"], "memory", "{queue}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(fixture.of("run.open")?.is_empty());
        assert!(fixture.of("run.phase")?.is_empty());
        assert!(!fixture.worktree(&task(1)).exists());
        assert!(!fixture.run_home(run).exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_reviewer_slot_stays_free_of_task_runs() -> TestResult {
        // Enough for the reserve and the estimate, but not for the slot.
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, RESERVE_MB + 4096).await?;
        let answer = fixture.dispatch(&task(1)).await?;

        assert_eq!(codes(&answer), ["run_admission_refused"], "{answer}");
        let queue = fixture.queue().await?;
        assert_eq!(queue["admission"]["reviewer_slot_mb"], 768, "{queue}");
        assert_eq!(queue["admission"]["reserve_mb"], 2048, "{queue}");
        assert_eq!(queue["runs"][0]["waiting"], "memory", "{queue}");
        Ok(())
    }

    #[tokio::test]
    async fn queued_run_starts_within_35s_of_rising_reading() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, 1024).await?;
        let _still = stop_clock();
        let answer = fixture.dispatch(&task(1)).await?;
        assert_eq!(codes(&answer), ["run_admission_refused"], "{answer}");
        // The retry timer is set once its task ran.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "QUEUED"), ["RUN-00000001"], "{queue}");

        fixture.set_memory_mb(FLOOR_MB);
        tokio::time::advance(Duration::from_secs(35)).await;
        // The clock moves no further, so the Run opens by then or never.
        settled(|| Ok(!fixture.of("run.open")?.is_empty())).await?;
        let queue = fixture.queue().await?;
        assert_eq!(runs_with(&queue, "RUNNING"), ["RUN-00000001"], "{queue}");
        Ok(())
    }

    #[tokio::test]
    async fn one_admission_waiting_notice_after_ten_minutes_cleared_at_start() -> TestResult {
        let fixture = Fixture::new("report", SUBSCRIPTION, 1, 1024).await?;
        let _still = stop_clock();
        let answer = fixture.dispatch(&task(1)).await?;
        assert_eq!(codes(&answer), ["run_admission_refused"], "{answer}");
        let waiting = |fixture: &Fixture| -> Result<Vec<Value>, Box<dyn Error>> {
            Ok(fixture
                .of("notice")?
                .into_iter()
                .filter(|notice| notice["code"] == "admission_waiting")
                .collect())
        };

        let last = Duration::from_millis(1);
        tokio::time::advance(NOTICE_AFTER - last).await;
        fixture.hub.scheduler.admit(&fixture.hub).await;
        assert!(waiting(&fixture)?.is_empty(), "no notice before 10 minutes");
        tokio::time::advance(last).await;
        // The first pass files the notice, the later one files no second.
        for _ in 0..2 {
            fixture.hub.scheduler.admit(&fixture.hub).await;
            tokio::time::advance(NOTICE_AFTER).await;
        }
        let filed = waiting(&fixture)?;
        assert_eq!(filed.len(), 1, "{filed:?}");
        assert_eq!(filed[0]["cleared"], false);
        let text = filed[0]["text"].as_str().unwrap_or("");
        assert!(text.contains("available 1024 MB"), "{text}");
        assert!(
            text.ends_with("free memory or lower hub.max_runs"),
            "{text}"
        );

        fixture.set_memory_mb(FLOOR_MB);
        // The retry timer alone starts the Run now. It is set anew after each
        // pass, so the clock moves until one fired after the memory rose.
        while fixture.of("run.open")?.is_empty() {
            tokio::time::advance(RETRY_EVERY).await;
            std::thread::sleep(Duration::from_millis(10));
        }
        settled(|| Ok(waiting(&fixture)?.len() == 2)).await?;
        let notices = waiting(&fixture)?;
        assert_eq!(notices[1]["cleared"], true, "{notices:?}");
        assert_eq!(notices[1]["key"], notices[0]["key"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn six_claude_runs_live_under_max_runs_6() -> TestResult {
        let layer = format!("{SUBSCRIPTION}[hub]\nmax_runs = 6\n");
        let fixture = Fixture::new("sleep", &layer, 7, 64 * 1024).await?;
        let mut runs = Vec::new();
        for number in 1..=7 {
            let answer = fixture.dispatch(&task(number)).await?;
            let run = answer["run"].as_str().ok_or(format!("no Run: {answer}"))?;
            runs.push(run.to_owned());
        }

        // Each of the six admitted workers says hello and stays live.
        let deadline = tokio::time::Instant::now() + WAIT;
        while fixture
            .of("run.phase")?
            .iter()
            .filter(|phase| phase["phase"] == "hello")
            .count()
            < 6
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "six workers did not start"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let queue = fixture.queue().await?;
        // A Run that ended is not in the queue; these say why it did.
        let (errors, ends) = (fixture.of("run.error")?, fixture.of("run.status")?);
        let why = format!("{queue}\nrun.error: {errors:?}\nrun.status: {ends:?}");
        assert_eq!(runs_with(&queue, "RUNNING"), runs[..6], "{why}");
        assert_eq!(runs_with(&queue, "QUEUED"), runs[6..], "{why}");
        assert_eq!(queue["runs"][6]["waiting"], "max_runs", "{queue}");
        assert_eq!(queue["admission"]["live_runs"], 6, "{queue}");
        assert_eq!(queue["admission"]["max_runs"], 6, "{queue}");
        assert!(fixture.of("run.status")?.iter().all(|status| {
            !["COMPLETED", "FAILED", "CANCELLED"].contains(&status["status"].as_str().unwrap_or(""))
        }));

        // A Run's end admits the seventh at once, not at the next timer.
        let cancelled = fixture.cancel(&runs[0]).await?;
        assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let queue = fixture.queue().await?;
            if runs_with(&queue, "RUNNING").contains(&runs[6]) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{queue}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for run in &runs[1..] {
            let cancelled = fixture.cancel(run).await?;
            assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
        }
        Ok(())
    }

    /// The tests whose Runs are shell scripts, which only Linux builds.
    #[cfg(target_os = "linux")]
    mod with_reviewers {
        use std::error::Error;
        use std::time::Duration;

        use serde_json::Value;

        use crate::scheduler::queue::testing::{
            Fixture, SUBSCRIPTION, TestResult, WAIT, runs_with, task,
        };
        use crate::worker::supervise::tests::shell_worker;

        /// A hub that admits two Task Runs, each of which asks for a review and
        /// ends once it is decided. A reviewer Run ends once the file named after
        /// it is in the folder this returns too.
        async fn two_reviewed() -> Result<(Fixture, tempfile::TempDir), Box<dyn Error>> {
            let gates = tempfile::tempdir()?;
            let script = format!(
                r#"
case "$EAWF_RUN" in RUN-00000001 | RUN-00000002) ;; *)
  while [ ! -e '{}'/"$EAWF_RUN" ]; do sleep 0.05; done
  exec "$0" report ;;
esac
exec 3<&0
"$0" report < /dev/null | {{
  IFS= read -r hello
  printf '%s\n' "$hello"
  printf '{{"kind":"guard.judge","id":1,"run":"%s","tool":"Read","class":"fs.read_path","target_class":"outside","input_digest":"sha256:%064d"}}\n' "$EAWF_RUN" 0
  IFS= read -r line <&3
  IFS= read -r line <&3
  cat
}}"#,
                gates.path().display()
            );
            let launcher = shell_worker(&script)?;
            let layer = format!("{SUBSCRIPTION}\n[hub]\nmax_runs = 2\n");
            let fixture = Fixture::with("report", &layer, 2, u64::MAX >> 20, |workers| {
                workers.launcher = launcher;
            })
            .await?;
            for number in 1..=2 {
                fixture.dispatch(&task(number)).await?;
            }
            Ok((fixture, gates))
        }

        /// Waits until the queue of `fixture` lists the RUNNING Runs `running`
        /// and the QUEUED Runs `queued`, and returns it.
        async fn lists(
            fixture: &Fixture,
            running: &[&str],
            queued: &[&str],
        ) -> Result<Value, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + WAIT;
            loop {
                let queue = fixture.queue().await?;
                if runs_with(&queue, "RUNNING") == running && runs_with(&queue, "QUEUED") == queued
                {
                    return Ok(queue);
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("not {running:?} and {queued:?}: {queue}").into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn reviewer_slot_admits_one_reviewer_run_outside_the_pool() -> TestResult {
            let (fixture, gates) = two_reviewed().await?;
            let [one, two, first, second] = [
                "RUN-00000001",
                "RUN-00000002",
                "RUN-00000003",
                "RUN-00000004",
            ];

            let queue = lists(&fixture, &[one, two, first], &[second]).await?;
            assert_eq!(queue["admission"]["max_runs"], 2, "{queue}");
            assert_eq!(queue["admission"]["live_runs"], 2, "{queue}");
            assert_eq!(queue["runs"][3]["waiting"], "reviewer_slot", "{queue}");

            std::fs::write(gates.path().join(first), "")?;
            takes_over(&fixture, first, second).await?;
            std::fs::write(gates.path().join(second), "")?;
            lists(&fixture, &[], &[]).await?;
            Ok(())
        }

        /// Waits until the reviewer Run `first` ended and `second` has its slot.
        async fn takes_over(fixture: &Fixture, first: &str, second: &str) -> TestResult {
            let deadline = tokio::time::Instant::now() + WAIT;
            loop {
                let queue = fixture.queue().await?;
                let running = runs_with(&queue, "RUNNING");
                let runs = |run: &str| running.iter().any(|running| running == run);
                assert!(
                    !(runs(first) && runs(second)),
                    "both have the slot: {queue}"
                );
                if runs(second) {
                    return Ok(());
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("{second} does not start: {queue}").into());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn reviewer_slot_wait_ends_with_the_run_that_asked() -> TestResult {
            let (fixture, _gates) = two_reviewed().await?;
            let queue = lists(
                &fixture,
                &["RUN-00000001", "RUN-00000002", "RUN-00000003"],
                &["RUN-00000004"],
            )
            .await?;
            // Which author's reviewer waits depends on who asked first. The
            // queue lists the Runs in key order, the authors first.
            let (waits, stays) = if queue["runs"][2]["task"] == queue["runs"][0]["task"] {
                ("RUN-00000002", "RUN-00000001")
            } else {
                ("RUN-00000001", "RUN-00000002")
            };

            fixture.cancel(waits).await?;

            lists(&fixture, &[stays, "RUN-00000003"], &[]).await?;
            assert!(
                fixture
                    .of("run.status")?
                    .iter()
                    .any(|set| set["run"] == "RUN-00000004" && set["status"] == "CANCELLED")
            );
            fixture.cancel(stays).await?;
            lists(&fixture, &[], &[]).await?;
            Ok(())
        }
    }
}
