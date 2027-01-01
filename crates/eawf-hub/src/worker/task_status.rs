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
}

impl RunMove {
    /// The statuses a Task in `status` goes through, in order; none when the
    /// move is made already or something else decided about the Task since.
    const fn path(self, status: TaskStatus) -> &'static [TaskStatus] {
        use TaskStatus::{Claimed, Failed, Planned, ReadyToIntegrate, Running};
        match (self, status) {
            (Self::Created, Planned) => &[Claimed],
            (Self::Started, Claimed) => &[Running],
            // A Run that failed before it was RUNNING did not start.
            (Self::Cancelled, Claimed | Running) | (Self::Failed, Claimed) => &[Planned],
            (Self::Failed, Running) => &[Failed],
            (Self::Proved, Running) => &[ReadyToIntegrate],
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
        let ends = matches!(moved, RunMove::Cancelled | RunMove::Failed);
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
        state
            .submit(NewRecord {
                actor: HUB_ACTOR.to_owned(),
                body: Body::TaskStatus(TaskStatusSet {
                    task: task.clone(),
                    status: *status,
                    request: None,
                }),
            })?
            .await?;
    }
    Ok(())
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

    use super::RunMove;

    #[test]
    fn task_status_moves_take_lifecycle_edges_and_repeat_without_effect() {
        for moved in [
            RunMove::Created,
            RunMove::Started,
            RunMove::Cancelled,
            RunMove::Failed,
            RunMove::Proved,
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
            ] {
                assert!(moved.path(status).is_empty(), "{moved:?} from {status:?}");
            }
        }
    }
}
