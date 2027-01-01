//! The journal of a Batch's steps, which recovery reads after a restart.
//!
//! Each step of a Batch loop that completes appends one `batch.step`
//! record to the repository's run stream before the next step begins.
//! The writer acknowledges a record only once its group is synced, so a
//! recorded step is a done step, and a hub that dies loses at most the
//! step in progress.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{BatchKey, RunKey, TaskKey};
use eawf_model::status::TaskStatus;
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{BatchStep, BatchStepDone, BatchStepName, Body, UtcMillis};

use crate::index::{Index, RunsLoaded};
use crate::repo_state::RepoState;
use crate::worker::task_status::task_status;

/// The actor of every step the hub journals.
const HUB_ACTOR: &str = "hub";

/// Appends the completed `step` of `batch` to the journal of `state`, for
/// `task` and `run` where the step has them, stamped now. It takes the
/// repository's mutation guard, so the caller does not hold it.
///
/// The steps of each Task of a Batch follow in order: `dispatched`,
/// `reported`, `committed`, `gated`, `landed`; a new `dispatched` may follow
/// any of them but `landed`. `audited` names no Task and follows once every
/// Task of the Batch that is not dropped or cancelled last recorded `landed`.
///
/// Returns once the record is synced and the index holds it.
///
/// # Errors
///
/// Returns [`StoreError::Refused`] with the code `illegal_transition` for a
/// step out of that order, [`StoreError::Clock`] when the system clock cannot
/// be read as a UTC time, [`StoreError::Busy`] when the writer's queue is
/// full, [`StoreError::WriterStopped`] when the writer ended and the store's
/// refusal of a `run` stream that cannot be read; nothing is journalled then.
pub async fn append(
    state: &RepoState,
    batch: BatchKey,
    task: Option<TaskKey>,
    run: Option<RunKey>,
    step: BatchStepDone,
) -> Result<(), StoreError> {
    let alone = state.mutating().await;
    let runs = state.load_runs_locked(&alone).await?;
    let record = BatchStep {
        batch,
        task,
        run,
        step,
        at: now()?,
    };
    state
        .read(|index| in_order(index, runs, &record))
        .map_err(|message| {
            StoreError::Refused(Box::new(DomainError {
                code: ErrorCode::IllegalTransition,
                message,
                entity_ref: Some(record.batch.to_string()),
                guard: None,
                remediation: String::new(),
            }))
        })?;
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::BatchStep(record),
        })?
        .await
        .map(drop)
}

/// Checks that `step` may follow what `index` holds of its Batch.
///
/// # Errors
///
/// Returns the message that names the step and what it would follow.
fn in_order(index: &Index, runs: RunsLoaded, step: &BatchStep) -> Result<(), String> {
    let batch = step.batch.as_str();
    let steps = index.last_steps(batch, runs);
    let last = |task: &str| Some(name(&steps?.get(task)?.step));
    let next = name(&step.step);
    if next == BatchStepName::Audited {
        if let Some(task) = &step.task {
            return Err(format!("audited is a step of {batch}, not of {task}"));
        }
        let waits = index.batch_tasks(batch).iter().find(|task| {
            let given_up = matches!(
                task_status(index, task, runs),
                Some(TaskStatus::Dropped | TaskStatus::Cancelled)
            );
            !given_up && last(task.as_str()) != Some(BatchStepName::Landed)
        });
        return match waits {
            Some(task) => Err(format!("{batch} is not audited yet: {task} has not landed")),
            None => Ok(()),
        };
    }
    let Some(task) = &step.task else {
        return Err(format!("the step {next:?} of {batch} names no Task"));
    };
    let last = last(task.as_str());
    let follows = match next {
        BatchStepName::Dispatched => last != Some(BatchStepName::Landed),
        BatchStepName::Reported
        | BatchStepName::Committed
        | BatchStepName::Gated
        | BatchStepName::Landed
        | BatchStepName::Audited => last.and_then(next_step) == Some(next),
    };
    if follows {
        Ok(())
    } else {
        Err(format!(
            "the step {next:?} of {task} in {batch} does not follow {last:?}"
        ))
    }
}

/// Where one Batch loop stands after a restart: a step it runs next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Continuation {
    /// The Batch.
    pub batch: BatchKey,
    /// The Task of the step to run next; `None` for the audit of the Batch.
    pub task: Option<TaskKey>,
    /// The Run of the last recorded step, where it has one.
    pub run: Option<RunKey>,
    /// The step the loop runs next.
    pub next: BatchStepName,
}

/// Returns the step the loop runs for a Task after its step `last`; `None`
/// after `landed`, its last one, and after `audited`, which is of the Batch.
#[must_use]
pub const fn next_step(last: BatchStepName) -> Option<BatchStepName> {
    match last {
        BatchStepName::Dispatched => Some(BatchStepName::Reported),
        BatchStepName::Reported => Some(BatchStepName::Committed),
        BatchStepName::Committed => Some(BatchStepName::Gated),
        BatchStepName::Gated => Some(BatchStepName::Landed),
        BatchStepName::Landed | BatchStepName::Audited => None,
    }
}

/// Returns where the loops of the Batches of `steps`, given in log order,
/// stand, in Batch then Task key order: one [`Continuation`] per Task whose
/// last step is not `landed`, at the step after it. A Batch whose journalled
/// Tasks have all landed with no audit since has one for its audit; a Task
/// never dispatched has no step, so it is not known here.
#[must_use]
pub fn continuations(steps: &[BatchStep]) -> Vec<Continuation> {
    let mut last: BTreeMap<&str, BTreeMap<Option<&str>, &BatchStep>> = BTreeMap::new();
    for step in steps {
        let batch = last.entry(step.batch.as_str()).or_default();
        if name(&step.step) == BatchStepName::Landed {
            // An audit from before this landing did not see it.
            batch.remove(&None);
        }
        batch.insert(step.task.as_ref().map(TaskKey::as_str), step);
    }
    last.into_values()
        .flat_map(|batch| {
            let audited = batch.contains_key(&None);
            let open: Vec<Continuation> = batch
                .values()
                .filter_map(|step| {
                    Some(Continuation {
                        batch: step.batch.clone(),
                        task: step.task.clone(),
                        run: step.run.clone(),
                        next: next_step(name(&step.step))?,
                    })
                })
                .collect();
            match batch.into_values().next() {
                Some(landed) if open.is_empty() && !audited => vec![Continuation {
                    batch: landed.batch.clone(),
                    task: None,
                    run: None,
                    next: BatchStepName::Audited,
                }],
                _ => open,
            }
        })
        .collect()
}

/// The name of a completed step.
pub(crate) const fn name(step: &BatchStepDone) -> BatchStepName {
    match step {
        BatchStepDone::Dispatched(_) => BatchStepName::Dispatched,
        BatchStepDone::Reported(_) => BatchStepName::Reported,
        BatchStepDone::Committed(_) => BatchStepName::Committed,
        BatchStepDone::Gated(_) => BatchStepName::Gated,
        BatchStepDone::Audited(_) => BatchStepName::Audited,
        BatchStepDone::Landed(_) => BatchStepName::Landed,
    }
}

/// Returns the current time as a record time.
///
/// # Errors
///
/// Returns [`StoreError::Clock`] for a clock before 1970 or past 9999.
fn now() -> Result<UtcMillis, StoreError> {
    let clock = |reason: String| StoreError::Clock { reason };
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| clock(error.to_string()))?;
    let text = eawf_layout::civil::rfc3339_millis(since.as_secs(), since.subsec_millis());
    UtcMillis::try_from(text).map_err(|error| clock(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_store::record::{
        AuditedRef, BatchStep, BatchStepDone, BatchStepName, Body, CommittedRef, DispatchedRef,
        GatedRef, LandedRef, ObjectId, Payload, PlanApplied, Record, ReportedRef, UtcMillis,
        Verdict,
    };
    use serde_json::{Value, json};

    use super::{Continuation, continuations, in_order, next_step};
    use crate::index::Index;

    type TestResult = Result<(), Box<dyn Error>>;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const AT: &str = "2027-01-14T09:12:40.118Z";

    fn step(
        batch: &str,
        task: Option<&str>,
        done: BatchStepDone,
    ) -> Result<BatchStep, Box<dyn Error>> {
        Ok(BatchStep {
            batch: batch.parse()?,
            task: task.map(str::parse).transpose()?,
            run: Some("RUN-00000001".parse()?),
            step: done,
            at: UtcMillis::try_from(AT.to_owned())?,
        })
    }

    fn dispatched() -> BatchStepDone {
        BatchStepDone::Dispatched(DispatchedRef {
            provider_session: "session".to_owned(),
            head: None,
            had_changes: false,
        })
    }

    fn reported() -> BatchStepDone {
        BatchStepDone::Reported(ReportedRef {
            verdict: Verdict::Pass,
        })
    }

    fn committed() -> Result<BatchStepDone, Box<dyn Error>> {
        Ok(BatchStepDone::Committed(CommittedRef {
            sha: ObjectId::try_from(SHA.to_owned())?,
            tree: ObjectId::try_from(SHA.to_owned())?,
        }))
    }

    fn gated() -> BatchStepDone {
        BatchStepDone::Gated(GatedRef {
            commit: None,
            passed: true,
            failed: Vec::new(),
        })
    }

    fn landed() -> Result<BatchStepDone, Box<dyn Error>> {
        Ok(BatchStepDone::Landed(LandedRef {
            sha: ObjectId::try_from(SHA.to_owned())?,
            source: ObjectId::try_from(SHA.to_owned())?,
            onto: ObjectId::try_from(SHA.to_owned())?,
        }))
    }

    fn audited() -> Result<BatchStepDone, Box<dyn Error>> {
        Ok(BatchStepDone::Audited(AuditedRef {
            audit_run: "RUN-00000009".parse()?,
            verdict: Verdict::Pass,
            round: 1,
            commit: ObjectId::try_from(SHA.to_owned())?,
            failed: Vec::new(),
        }))
    }

    /// An index the steps of a test are checked against and applied to.
    struct Log {
        index: Index,
        seq: u64,
    }

    impl Log {
        /// A log that holds BAT-0001 with the Tasks ABC-0001 and ABC-0002, in
        /// the given statuses.
        fn new(statuses: [&str; 2]) -> Result<Self, Box<dyn Error>> {
            let task = |key: &str, status: &str| {
                json!({
                    "key": key, "title": "t", "kind": "feature", "origin": null, "intent": "i",
                    "criteria": [{"id": "c1", "text": "it works"}], "write_claims": ["src/"],
                    "batch": "BAT-0001", "gates": [], "status": status,
                })
            };
            let plan: Value = json!({
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                    "status": "ACTIVE", "branch": "feature/parser", "base": SHA,
                },
                "batches": [{
                    "key": "BAT-0001", "milestone": "MLS-0001", "status": "ACTIVE", "title": "b",
                }],
                "tasks": [task("ABC-0001", statuses[0]), task("ABC-0002", statuses[1])],
                "cancelled": [],
            });
            let mut log = Self {
                index: Index::default(),
                seq: 0,
            };
            log.apply(Body::PlanApplied(Box::new(serde_json::from_value::<
                PlanApplied,
            >(plan)?)))?;
            Ok(log)
        }

        fn apply(&mut self, body: Body) -> TestResult {
            self.index.apply(Record {
                seq: self.seq,
                prev: None,
                at: UtcMillis::try_from(AT.to_owned())?,
                actor: "hub".to_owned(),
                repo: "ABC".parse()?,
                payload: Payload::Inline(body),
            });
            self.seq += 1;
            Ok(())
        }

        /// Whether `done` may be the next step of `task`, or of the Batch.
        fn takes(&self, task: Option<&str>, done: BatchStepDone) -> Result<bool, Box<dyn Error>> {
            let runs = self.index.runs_loaded().ok_or("no stream is deferred")?;
            Ok(in_order(&self.index, runs, &step("BAT-0001", task, done)?).is_ok())
        }

        /// Applies `done`, which must be in order.
        fn add(&mut self, task: Option<&str>, done: BatchStepDone) -> TestResult {
            let runs = self.index.runs_loaded().ok_or("no stream is deferred")?;
            let step = step("BAT-0001", task, done)?;
            in_order(&self.index, runs, &step)?;
            self.apply(Body::BatchStep(step))
        }
    }

    /// The steps of one Task in their order.
    fn all_steps() -> Result<[BatchStepDone; 5], Box<dyn Error>> {
        Ok([dispatched(), reported(), committed()?, gated(), landed()?])
    }

    #[test]
    fn journal_checks_the_mixed_steps_of_two_tasks_each_in_its_own_order() -> TestResult {
        let mut log = Log::new(["RUNNING", "RUNNING"])?;
        let (one, two) = (Some("ABC-0001"), Some("ABC-0002"));
        assert!(!log.takes(one, reported())?, "nothing is dispatched");
        log.add(one, dispatched())?;
        assert!(!log.takes(two, reported())?, "only the other is dispatched");
        log.add(two, dispatched())?;
        log.add(one, reported())?;
        log.add(one, committed()?)?;
        assert!(!log.takes(two, gated())?, "only the other is committed");
        assert!(!log.takes(one, committed()?)?, "a step is not repeated");
        log.add(two, reported())?;
        log.add(one, gated())?;
        log.add(two, committed()?)?;
        assert!(!log.takes(two, landed()?)?, "only the other is gated");
        log.add(one, landed()?)?;
        log.add(two, gated())?;
        log.add(two, landed()?)
    }

    #[test]
    fn journal_takes_a_new_dispatch_after_any_step_but_landed() -> TestResult {
        let task = Some("ABC-0001");
        let mut log = Log::new(["RUNNING", "PLANNED"])?;
        for done in 1..5 {
            for step in all_steps()?.into_iter().take(done) {
                log.add(task, step)?;
            }
            assert!(log.takes(task, dispatched())?, "after {done} steps");
        }
        for step in all_steps()? {
            log.add(task, step)?;
        }
        assert!(!log.takes(task, dispatched())?, "a landed Task is done");
        Ok(())
    }

    #[test]
    fn journal_refuses_an_audit_while_a_task_has_not_landed() -> TestResult {
        let mut log = Log::new(["RUNNING", "RUNNING"])?;
        for step in all_steps()? {
            log.add(Some("ABC-0001"), step)?;
        }
        assert!(!log.takes(None, audited()?)?, "ABC-0002 has no step");
        for step in all_steps()? {
            assert!(!log.takes(None, audited()?)?);
            log.add(Some("ABC-0002"), step)?;
        }
        assert!(!log.takes(Some("ABC-0002"), audited()?)?, "it names a Task");
        log.add(None, audited()?)?;
        log.add(None, audited()?)
    }

    #[test]
    fn journal_audit_does_not_wait_for_a_task_that_was_given_up() -> TestResult {
        for given_up in ["CANCELLED", "DROPPED"] {
            let mut log = Log::new(["RUNNING", given_up])?;
            for step in all_steps()? {
                log.add(Some("ABC-0001"), step)?;
            }
            assert!(log.takes(None, audited()?)?, "{given_up}");
        }
        Ok(())
    }

    #[test]
    fn journal_refuses_a_task_step_that_names_no_task() -> TestResult {
        let log = Log::new(["RUNNING", "RUNNING"])?;
        assert!(!log.takes(None, dispatched())?);
        Ok(())
    }

    #[test]
    fn next_step_follows_the_loop_and_ends_after_landed() {
        let order = [
            BatchStepName::Dispatched,
            BatchStepName::Reported,
            BatchStepName::Committed,
            BatchStepName::Gated,
            BatchStepName::Landed,
        ];
        for pair in order.windows(2) {
            assert_eq!(next_step(pair[0]), Some(pair[1]));
        }
        assert_eq!(next_step(BatchStepName::Landed), None);
        assert_eq!(next_step(BatchStepName::Audited), None);
    }

    #[test]
    fn continuations_of_no_step_are_none() {
        assert!(continuations(&[]).is_empty());
    }

    #[test]
    fn continuations_audit_a_batch_once_all_its_journalled_tasks_landed() -> TestResult {
        let audit = Continuation {
            batch: "BAT-0001".parse()?,
            task: None,
            run: None,
            next: BatchStepName::Audited,
        };
        let mut steps = vec![step("BAT-0001", Some("ABC-0001"), landed()?)?];
        assert_eq!(continuations(&steps), std::slice::from_ref(&audit));
        steps.push(step("BAT-0001", None, audited()?)?);
        assert!(continuations(&steps).is_empty(), "the Batch is audited");
        steps.push(step("BAT-0001", Some("ABC-0002"), landed()?)?);
        assert_eq!(continuations(&steps), [audit], "a Task landed since");
        Ok(())
    }

    #[test]
    fn continuations_take_each_task_from_its_last_step_in_key_order() -> TestResult {
        let steps = [
            step("BAT-0002", Some("ABC-0002"), dispatched())?,
            step("BAT-0001", Some("ABC-0003"), committed()?)?,
            step("BAT-0001", Some("ABC-0001"), dispatched())?,
            step("BAT-0002", Some("ABC-0002"), gated())?,
            step("BAT-0002", Some("ABC-0004"), landed()?)?,
        ];
        let next = |batch: &str, task: &str, next| -> Result<_, Box<dyn Error>> {
            Ok(Continuation {
                batch: batch.parse()?,
                task: Some(task.parse()?),
                run: Some("RUN-00000001".parse()?),
                next,
            })
        };
        assert_eq!(
            continuations(&steps),
            [
                next("BAT-0001", "ABC-0001", BatchStepName::Reported)?,
                next("BAT-0001", "ABC-0003", BatchStepName::Gated)?,
                next("BAT-0002", "ABC-0002", BatchStepName::Landed)?,
            ]
        );
        Ok(())
    }
}
