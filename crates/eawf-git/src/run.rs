//! The one place this crate starts `git`.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;

/// Why a git call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitError {
    /// The program could not be started.
    #[error("cannot run git: {detail}")]
    Spawn {
        /// The operating system's message.
        detail: String,
    },
    /// git ran and exited other than as the call expects.
    #[error("git {command} exited with {status}: {stderr}")]
    Failed {
        /// The arguments after `-C <dir>`, joined by spaces.
        command: String,
        /// The exit status; `signal` when a signal ended git.
        status: String,
        /// git's standard error, trimmed.
        stderr: String,
    },
}

/// What one git call gave back.
pub(crate) struct Output {
    /// The exit status; `None` when a signal ended git.
    pub(crate) status: Option<i32>,
    /// Standard output, decoded lossily.
    pub(crate) stdout: String,
    /// Standard error, decoded lossily and trimmed.
    pub(crate) stderr: String,
}

/// Runs `git -C <dir> <args>` with standard input closed and returns what
/// it gave back, whatever its status.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started.
pub(crate) fn output<I, S>(dir: &Path, args: I) -> Result<Output, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| GitError::Spawn {
            detail: error.to_string(),
        })?;
    Ok(Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

/// Runs `git -C <dir> <args>` and returns its standard output.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it exits other than 0.
pub(crate) fn checked<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, GitError> {
    let output = output(dir, args)?;
    if output.status == Some(0) {
        return Ok(output.stdout);
    }
    Err(failed(args, &output))
}

/// Builds the [`GitError::Failed`] of a call that gave `output`.
pub(crate) fn failed<S: AsRef<OsStr>>(args: &[S], output: &Output) -> GitError {
    GitError::Failed {
        command: args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" "),
        status: output
            .status
            .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        stderr: output.stderr.clone(),
    }
}
