//! The journal of a Batch's steps, which recovery reads after a restart.
//!
//! Each step of a Batch loop that completes appends one `batch.step`
//! record to the repository's run stream before the next step begins.
//! The writer acknowledges a record only once its group is synced, so a
//! recorded step is a done step, and a hub that dies loses at most the
//! step in progress.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_model::keys::{BatchKey, RunKey, TaskKey};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{BatchStep, BatchStepDone, BatchStepName, Body, UtcMillis};

use crate::repo_state::RepoState;

/// The actor of every step the hub journals.
const HUB_ACTOR: &str = "hub";

/// Appends the completed `step` of `batch` to the journal of `state`, for
/// `task` and `run` where the step has them, stamped now.
///
/// Returns once the record is synced and the index holds it.
///
/// # Errors
///
/// Returns [`StoreError::Clock`] when the system clock cannot be read as
/// a UTC time, [`StoreError::Busy`] when the writer's queue is full and
/// [`StoreError::WriterStopped`] when the writer ended; nothing is
/// journalled then.
pub async fn append(
    state: &RepoState,
    batch: BatchKey,
    task: Option<TaskKey>,
    run: Option<RunKey>,
    step: BatchStepDone,
) -> Result<(), StoreError> {
    let record = BatchStep {
        batch,
        task,
        run,
        step,
        at: now()?,
    };
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::BatchStep(record),
        })?
        .await
        .map(drop)
}

/// Where one Batch loop stands after a restart: the step it runs next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Continuation {
    /// The Batch.
    pub batch: BatchKey,
    /// The Task of the step to run next; `None` for a Batch-wide step.
    pub task: Option<TaskKey>,
    /// The Run of the last recorded step, where it has one.
    pub run: Option<RunKey>,
    /// The step the loop runs next.
    pub next: BatchStepName,
}

/// Returns the step a Batch loop runs after the step `last`; `None` after
/// `landed`, which ends the loop.
#[must_use]
pub const fn next_step(last: BatchStepName) -> Option<BatchStepName> {
    match last {
        BatchStepName::Dispatched => Some(BatchStepName::Reported),
        BatchStepName::Reported => Some(BatchStepName::Committed),
        BatchStepName::Committed => Some(BatchStepName::Gated),
        BatchStepName::Gated => Some(BatchStepName::Audited),
        BatchStepName::Audited => Some(BatchStepName::Landed),
        BatchStepName::Landed => None,
    }
}

/// Returns where each Batch loop of `steps`, given in log order, stands:
/// one [`Continuation`] per Batch whose last step is not `landed`, at the
/// step after that last one, in Batch key order. A Task step names the
/// Task of the step to run next; a Batch-wide one names none.
#[must_use]
pub fn continuations(steps: &[BatchStep]) -> Vec<Continuation> {
    let mut last: BTreeMap<&str, &BatchStep> = BTreeMap::new();
    for step in steps {
        last.insert(step.batch.as_str(), step);
    }
    last.into_values()
        .filter_map(|step| {
            let next = next_step(name(&step.step))?;
            let task = match next {
                BatchStepName::Audited | BatchStepName::Landed => None,
                BatchStepName::Dispatched
                | BatchStepName::Reported
                | BatchStepName::Committed
                | BatchStepName::Gated => step.task.clone(),
            };
            Some(Continuation {
                batch: step.batch.clone(),
                task,
                run: step.run.clone(),
                next,
            })
        })
        .collect()
}

/// The name of a completed step.
const fn name(step: &BatchStepDone) -> BatchStepName {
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
        AuditedRef, BatchStep, BatchStepDone, BatchStepName, DispatchedRef, GatedRef, LandedRef,
        ObjectId, UtcMillis, Verdict,
    };

    use super::{Continuation, continuations, next_step};

    type TestResult = Result<(), Box<dyn Error>>;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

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
            at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned())?,
        })
    }

    fn dispatched() -> BatchStepDone {
        BatchStepDone::Dispatched(DispatchedRef {
            provider_session: "session".to_owned(),
        })
    }

    #[test]
    fn next_step_follows_the_loop_and_ends_after_landed() {
        let order = [
            BatchStepName::Dispatched,
            BatchStepName::Reported,
            BatchStepName::Committed,
            BatchStepName::Gated,
            BatchStepName::Audited,
            BatchStepName::Landed,
        ];
        for pair in order.windows(2) {
            assert_eq!(next_step(pair[0]), Some(pair[1]));
        }
        assert_eq!(next_step(BatchStepName::Landed), None);
    }

    #[test]
    fn continuations_of_no_step_are_none() {
        assert!(continuations(&[]).is_empty());
    }

    #[test]
    fn continuations_skip_a_landed_batch() -> TestResult {
        let landed = step(
            "BAT-0001",
            None,
            BatchStepDone::Landed(LandedRef {
                sha: ObjectId::try_from(SHA.to_owned())?,
            }),
        )?;
        assert!(continuations(&[landed]).is_empty());
        Ok(())
    }

    #[test]
    fn continuations_take_each_batch_from_its_last_step_in_key_order() -> TestResult {
        let steps = [
            step("BAT-0002", Some("ABC-0002"), dispatched())?,
            step("BAT-0001", Some("ABC-0001"), dispatched())?,
            step(
                "BAT-0002",
                Some("ABC-0002"),
                BatchStepDone::Gated(GatedRef { passed: true }),
            )?,
            step(
                "BAT-0003",
                None,
                BatchStepDone::Audited(AuditedRef {
                    audit_run: "RUN-00000009".parse()?,
                    verdict: Verdict::Pass,
                }),
            )?,
        ];
        let found = continuations(&steps);
        assert_eq!(
            found,
            vec![
                Continuation {
                    batch: "BAT-0001".parse()?,
                    task: Some("ABC-0001".parse()?),
                    run: Some("RUN-00000001".parse()?),
                    next: BatchStepName::Reported,
                },
                Continuation {
                    batch: "BAT-0002".parse()?,
                    task: None,
                    run: Some("RUN-00000001".parse()?),
                    next: BatchStepName::Audited,
                },
                Continuation {
                    batch: "BAT-0003".parse()?,
                    task: None,
                    run: Some("RUN-00000001".parse()?),
                    next: BatchStepName::Landed,
                },
            ]
        );
        Ok(())
    }
}
