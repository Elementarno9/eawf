//! `eawf status`: print the repository's status.

use std::collections::BTreeMap;
use std::io::{self, Write};

use eawf_cli::decode::Answer;
use eawf_model::protocol::StatusParams;
use eawf_model::status::Lifecycle as _;

use super::Invocation;
use crate::hub_call::{self, Hub};
use crate::usage::Failure;

/// Arguments of `eawf status`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf status`: sends `daemon.status` with the main checkout of
/// the repository the command runs in, so every linked worktree reports
/// the repository's one status.
///
/// # Errors
///
/// Returns the failures of the repository lookup and of the hub call.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let repo = hub_call::repository(invocation)?;
    let params = StatusParams {
        cwd: Some(repo.main_root),
    };
    Hub::connect(invocation)?.finish("daemon.status", &params, text)
}

/// Renders the hub's identity, then the repository's active Milestone, its
/// Batch with the Tasks by status and what it waits for, and the open Tasks.
fn text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Status(status) = answer else {
        return writeln!(out, "{}", serde_json::to_string(answer).unwrap_or_default());
    };
    writeln!(
        out,
        "hub: eawfd {} (pid {}, protocol {})",
        status.version, status.pid, status.protocol_version
    )?;
    if let Some(native) = &status.native {
        writeln!(
            out,
            "milestone: {}",
            native.active_milestone.as_deref().unwrap_or("none active")
        )?;
        if let Some(batch) = &native.batch {
            writeln!(out, "batch: {} {}", batch.key, batch.status.as_str())?;
            let mut by_status: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for task in &batch.tasks {
                let tasks = by_status.entry(task.status.as_str()).or_default();
                tasks.push(task.key.as_str());
            }
            for (status, tasks) in by_status {
                writeln!(out, "  {status}: {}", tasks.join(", "))?;
            }
            for waits in &batch.waits_for {
                writeln!(out, "  waits for: {waits}")?;
            }
        }
        writeln!(out, "open tasks: {}", native.open_task_count)?;
        for task in &native.open_tasks {
            writeln!(out, "  {task}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use eawf_cli::decode::Answer;
    use serde_json::json;

    use super::text;

    fn shown(batch: &serde_json::Value) -> Result<String, Box<dyn std::error::Error>> {
        let status = json!({
            "pid": 7, "version": "1.0.0", "protocol_version": "1.0",
            "started_at": "2027-01-14T09:12:40Z", "uptime_seconds": 1.0, "last_event_id": "3",
            "native": {
                "active_milestone": "MLS-0001", "open_task_count": 1, "open_tasks": ["ABC-0002"],
                "batch": batch,
            },
        });
        let answer = Answer::Status(serde_json::from_value(status)?);
        let mut out = Vec::new();
        text(&answer, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    #[test]
    fn status_shows_the_batch_its_tasks_by_status_and_what_it_waits_for()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = json!({
            "key": "BAT-0001", "status": "ACTIVE",
            "tasks": [
                {"key": "ABC-0001", "status": "COMPLETED"},
                {"key": "ABC-0002", "status": "RUNNING"},
                {"key": "ABC-0003", "status": "COMPLETED"},
            ],
            "waits_for": ["the Run of ABC-0002 is at work"],
        });
        assert_eq!(
            shown(&batch)?,
            "hub: eawfd 1.0.0 (pid 7, protocol 1.0)\n\
             milestone: MLS-0001\n\
             batch: BAT-0001 ACTIVE\n  \
             COMPLETED: ABC-0001, ABC-0003\n  \
             RUNNING: ABC-0002\n  \
             waits for: the Run of ABC-0002 is at work\n\
             open tasks: 1\n  \
             ABC-0002\n"
        );
        assert!(!shown(&json!(null))?.contains("batch:"));
        Ok(())
    }
}
