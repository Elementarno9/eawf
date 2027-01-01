//! Moving a Task of a Batch with the Run that does its work.
//!
//! The hub writes the Task's status record under the same hold of the
//! repository's mutation guard as the Run's, so no dispatch decides between
//! the two. A move the Task made already is not made again, so a caller may
//! repeat it. A Run created while its Task had no Batch moves nothing.

use eawf_model::keys::{RunKey, TaskKey};
use eawf_model::run::RunBinding;
use eawf_model::status::{EntityRef, EntityStatus, TaskStatus};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, EntityRow, TaskStatusSet};

use crate::index::{CurrentStatus, EntityKind, Index, RunsLoaded, is_terminal};
use crate::jail::review;
use crate::ops::dispatch::runs_of;
use crate::repo_state::RepoState;

/// The actor of the records this module writes.
const HUB_ACTOR: &str = "hub";

/// What became of a Run, as far as its Task goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunMove {
    /// It was created and waits to start.
    Created,
    /// It is RUNNING.
    Started,
    /// It was cancelled, before or after it started.
    Cancelled,
    /// Its work failed and no retry follows: it ended FAILED, its report
    /// says so, the hub refused to commit its work, or a gate did not prove
    /// it.
    Failed,
    /// Its work is committed and every gate of the Task passed on it.
    Proved,
    /// Its proved work is on the branch of the Milestone.
    Landed,
    /// Its proved work does not apply on the branch of the Milestone.
    Conflicted,
    /// Its work failed, and another Run is to do it.
    FixedNext,
    /// The hub stopped under it and it cannot go on, so its Task is to be
    /// dispatched anew.
    Lost,
}

impl RunMove {
    /// The statuses a Task in `status` goes through, in order; none when the
    /// move is made already or something else decided about the Task since.
    const fn path(self, status: TaskStatus) -> &'static [TaskStatus] {
        use TaskStatus::{Claimed, Completed, Failed, Planned, ReadyToIntegrate, Running};
        match (self, status) {
            (Self::Created, Planned) => &[Claimed],
            (Self::Started, Claimed) => &[Running],
            // A Run that failed before it was RUNNING did not start.
            (Self::Cancelled, Claimed | Running) | (Self::Failed, Claimed) => &[Planned],
            (Self::Failed, Running) => &[Failed],
            (Self::Proved, Running) => &[ReadyToIntegrate],
            (Self::Landed, ReadyToIntegrate) => &[Completed],
            (Self::Conflicted, ReadyToIntegrate) => &[Failed],
            (Self::FixedNext, Failed) => &[Planned],
            // A Task given back from CLAIMED waits for the operator, as its
            // Run did not start. This one did.
            (Self::Lost, Claimed) => &[Running, Planned],
            (Self::Lost, Running) => &[Planned],
            _ => &[],
        }
    }
}

/// Moves the Task of the Run `run` of `state` as `moved` says, under the
/// repository's mutation guard `alone`. Nothing is written for a Run that was
/// created while its Task had no Batch, as no guard was checked for it, or
/// that does not work for a Task, such as a reviewer Run, and nothing for the
/// end of a Run while another Run of the Task goes on.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or of a record.
pub(crate) async fn follow(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    run: &RunKey,
    moved: RunMove,
) -> Result<(), StoreError> {
    let runs = state.load_runs_locked(alone).await?;
    let Some((task, path)) = state.read(|index| {
        let task = task_of(index, runs, run)?;
        let ends = matches!(moved, RunMove::Cancelled | RunMove::Failed | RunMove::Lost);
        let goes_on = |(other, status): &(RunKey, _)| other != run && !is_terminal(*status);
        if ends && runs_of(index, runs, &task).iter().any(goes_on) {
            return None;
        }
        let path = moved.path(task_status(index, &task, runs)?);
        Some((task, path))
    }) else {
        return Ok(());
    };
    for status in path {
        write(state, &task, *status).await?;
    }
    Ok(())
}

/// Makes `task` of `state` PLANNED, which is CLAIMED or RUNNING and has no Run
/// at all, under the repository's mutation guard `alone`. Nothing is written
/// for any other Task.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or of the record.
pub(crate) async fn give_back(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    task: &TaskKey,
) -> Result<(), StoreError> {
    let runs = state.load_runs_locked(alone).await?;
    let is_held = state.read(|index| {
        let status = task_status(index, task, runs);
        matches!(status, Some(TaskStatus::Claimed | TaskStatus::Running))
            && runs_of(index, runs, task).is_empty()
    });
    if is_held {
        write(state, task, TaskStatus::Planned).await?;
    }
    Ok(())
}

/// Gives up `task` of `state`, whose Batch the operator stopped, under the
/// repository's mutation guard `alone`: a FAILED one becomes DROPPED and an
/// open one CANCELLED, or DROPPED when no plan took it in yet. One with a Run
/// that goes on stays.
///
/// Returns whether it is over.
///
/// # Errors
///
/// Returns the store's refusal of the `run` stream or of the record.
pub(crate) async fn give_up(
    state: &RepoState,
    alone: &tokio::sync::MutexGuard<'_, ()>,
    task: &TaskKey,
) -> Result<bool, StoreError> {
    let runs = state.load_runs_locked(alone).await?;
    let (status, goes_on) = state.read(|index| {
        let all = runs_of(index, runs, task);
        let goes_on = all.iter().any(|(_, status)| !is_terminal(*status));
        (task_status(index, task, runs), goes_on)
    });
    if goes_on {
        return Ok(false);
    }
    if let Some(next) = status.and_then(given_up) {
        write(state, task, next).await?;
    }
    Ok(true)
}

/// The status a Task in `status` gets when its Batch is stopped; `None` for
/// one that is over.
const fn given_up(status: TaskStatus) -> Option<TaskStatus> {
    match status {
        TaskStatus::Failed | TaskStatus::Draft | TaskStatus::Deferred => Some(TaskStatus::Dropped),
        TaskStatus::Planned
        | TaskStatus::Claimed
        | TaskStatus::Running
        | TaskStatus::ReadyToIntegrate => Some(TaskStatus::Cancelled),
        TaskStatus::Completed | TaskStatus::Dropped | TaskStatus::Cancelled => None,
    }
}

/// Writes that `task` has the status `status`.
///
/// # Errors
///
/// Returns the store's refusal of the record.
async fn write(state: &RepoState, task: &TaskKey, status: TaskStatus) -> Result<(), StoreError> {
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::TaskStatus(TaskStatusSet {
                task: task.clone(),
                status,
                request: None,
            }),
        })?
        .await
        .map(drop)
}

/// The Task whose work `run` does for the Batch it was created for; `None`
/// for any other Run, also when its Task has got a Batch since.
fn task_of(index: &Index, runs: RunsLoaded, run: &RunKey) -> Option<TaskKey> {
    let EntityRow::Run(row) = index.row(EntityKind::Run, run.as_str())? else {
        return None;
    };
    let RunBinding::Task(task) = &row.binding else {
        return None;
    };
    (index.run_batch(run.as_str()).is_some() && !review::is_reviewer(index, run, runs))
        .then(|| task.clone())
}

/// The current status of `task` in `index`; `None` for a Task no record names
/// and for an imported one whose status the current model lacks.
pub(crate) fn task_status(index: &Index, task: &TaskKey, runs: RunsLoaded) -> Option<TaskStatus> {
    match index.status(&EntityRef::Task(task.clone()), runs)? {
        CurrentStatus::Known(EntityStatus::Task(status)) => Some(status),
        CurrentStatus::Known(_) | CurrentStatus::Legacy(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use eawf_model::status::{Lifecycle as _, TaskStatus};

    use super::{RunMove, given_up, is_terminal};

    #[test]
    fn a_task_of_a_stopped_batch_is_dropped_when_failed_and_cancelled_when_open() {
        for &from in TaskStatus::ALL {
            let to = given_up(from);
            assert_eq!(to.is_none(), is_terminal(from), "{from:?}");
            if let Some(to) = to {
                assert!(from.has_edge(to), "{from:?} to {to:?}");
                let is_dropped = matches!(
                    from,
                    TaskStatus::Failed | TaskStatus::Draft | TaskStatus::Deferred
                );
                assert_eq!(to == TaskStatus::Dropped, is_dropped, "{from:?}");
            }
        }
    }

    #[test]
    fn task_status_moves_take_lifecycle_edges_and_repeat_without_effect() {
        for moved in [
            RunMove::Created,
            RunMove::Started,
            RunMove::Cancelled,
            RunMove::Failed,
            RunMove::Proved,
            RunMove::Landed,
            RunMove::Conflicted,
            RunMove::FixedNext,
            RunMove::Lost,
        ] {
            for &from in TaskStatus::ALL {
                let mut at = from;
                for &to in moved.path(from) {
                    assert!(at.has_edge(to), "{moved:?}: {at:?} to {to:?}");
                    at = to;
                }
                assert!(moved.path(at).is_empty(), "{moved:?} again from {at:?}");
            }
        }
    }

    /// The loop dispatches no Task that went from CLAIMED to PLANNED.
    #[test]
    fn task_status_moves_of_a_lost_run_tell_that_it_had_started() {
        let path = RunMove::Lost.path(TaskStatus::Claimed);
        assert_eq!(path, [TaskStatus::Running, TaskStatus::Planned]);
    }

    #[test]
    fn task_status_moves_leave_a_task_that_something_else_decided() {
        for status in [
            TaskStatus::Draft,
            TaskStatus::Deferred,
            TaskStatus::Dropped,
            TaskStatus::ReadyToIntegrate,
            TaskStatus::Completed,
            TaskStatus::Cancelled,
            TaskStatus::Failed,
        ] {
            for moved in [
                RunMove::Created,
                RunMove::Started,
                RunMove::Cancelled,
                RunMove::Failed,
                RunMove::Proved,
                RunMove::Lost,
            ] {
                assert!(moved.path(status).is_empty(), "{moved:?} from {status:?}");
            }
        }
    }
}
