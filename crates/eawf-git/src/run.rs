//! The one place this crate starts `git`.

use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eawf_platform::tree::ProcessTree;

/// How long a git call on a worktree a Run works in may take. The Run can
/// put a FIFO where git opens a file, which git then waits on without end.
pub const CALL_LIMIT: Duration = Duration::from_secs(60);

/// How often a git call whose output ended is asked whether it exited.
const EXIT_POLL: Duration = Duration::from_millis(1);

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
    /// git ran past its time limit and was killed with every program it
    /// started.
    #[error("git {command} did not end within {seconds} s and was killed")]
    TimedOut {
        /// The arguments after `-C <dir>`, joined by spaces.
        command: String,
        /// The limit, in seconds.
        seconds: u64,
        /// Whether git and every program it started are known to be gone.
        /// One that waits on a disk can outlive the kill.
        gone: bool,
    },
    /// The call could start a program other than git on a Run's worktree,
    /// and git cannot be told not to.
    #[error("git cannot be kept from starting a program through {what:?}")]
    Program {
        /// The configured name, as `filter.<name>`, or the call.
        what: String,
    },
    /// A path to add is or holds a repository of its own, in which git would
    /// start another git under that repository's configuration.
    #[error("{path} is a git repository of its own, which the hub does not add")]
    Nested {
        /// The repository, relative to the worktree.
        path: String,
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
/// it gave back, whatever its status. Never for a worktree a Run works in,
/// which [`crate::closed()`] is for.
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
        .map_err(|error| spawn_failed(&error))?;
    Ok(decoded(&output))
}

/// Decodes what a call gave back.
pub(crate) fn decoded(output: &std::process::Output) -> Output {
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

fn spawn_failed(error: &std::io::Error) -> GitError {
    GitError::Spawn {
        detail: error.to_string(),
    }
}

/// Runs `git -C <dir> <args>` with the standard input `input`, for at most
/// `limit`, after which git and every program it started are killed.
///
/// Returns what it gave back, whatever its status.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::TimedOut`] when `limit` passed before it ended; it says
/// whether all of them are gone.
pub(crate) fn within<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    limit: Duration,
    input: Stdio,
) -> Result<std::process::Output, GitError> {
    let mut call = eawf_layout::process::command("git");
    call.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = ProcessTree::spawn(&mut call).map_err(|error| spawn_failed(&error))?;
    let child = tree.child();
    let deadline = Instant::now() + limit;
    // Both are read at the same time, as git stops while either is full.
    let stdout = collected(child.stdout.take());
    let stderr = collected(child.stderr.take());
    let mut ended = || {
        let left = || deadline.saturating_duration_since(Instant::now());
        let stdout = stdout.recv_timeout(left()).ok()?;
        let stderr = stderr.recv_timeout(left()).ok()?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Some(std::process::Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
                Ok(None) if !left().is_zero() => std::thread::sleep(EXIT_POLL),
                Ok(None) | Err(_) => return None,
            }
        }
    };
    if let Some(output) = ended() {
        return Ok(output);
    }
    // What git did not finish stays unfinished whether or not the kill
    // succeeds, and the caller learns both.
    let gone = tree.kill().is_ok();
    Err(GitError::TimedOut {
        command: joined(args),
        seconds: limit.as_secs(),
        gone,
    })
}

/// Reads `pipe` to its end on a thread of its own, which outlives a killed
/// git only while a program that left git's process tree holds the pipe.
fn collected(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (send, collected) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // What was read before an error stands, as git's status decides.
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = send.send(bytes);
    });
    collected
}

/// [`output`] on a worktree a Run works in, for at most [`CALL_LIMIT`].
///
/// # Errors
///
/// As [`within`].
pub(crate) fn bounded<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Output, GitError> {
    within(dir, args, CALL_LIMIT, Stdio::null()).map(|output| decoded(&output))
}

/// Runs `git -C <dir> <args>` and returns its standard output.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it exits other than 0.
pub(crate) fn checked<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, GitError> {
    success(args, output(dir, args)?)
}

/// Returns the standard output of the call of `args` that gave `output`.
///
/// # Errors
///
/// Returns [`GitError::Failed`] when it exited other than 0.
pub(crate) fn success<S: AsRef<OsStr>>(args: &[S], output: Output) -> Result<String, GitError> {
    if output.status == Some(0) {
        return Ok(output.stdout);
    }
    Err(failed(args, &output))
}

/// Builds the [`GitError::Failed`] of a call that gave `output`.
pub(crate) fn failed<S: AsRef<OsStr>>(args: &[S], output: &Output) -> GitError {
    GitError::Failed {
        command: joined(args),
        status: output
            .status
            .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        stderr: output.stderr.clone(),
    }
}

/// Joins `args` by spaces, as an error names them.
pub(crate) fn joined<S: AsRef<OsStr>>(args: &[S]) -> String {
    args.iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::process::Stdio;
    use std::time::Duration;

    #[cfg(unix)]
    use super::GitError;
    use super::{CALL_LIMIT, within};

    #[test]
    fn a_git_call_on_a_worktree_gets_one_minute() {
        assert_eq!(CALL_LIMIT, Duration::from_secs(60));
    }

    #[cfg(unix)]
    #[test]
    fn a_git_call_that_does_not_end_is_killed_at_its_limit() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        // The read of a configuration that is a FIFO never ends.
        let fifo = dir.path().join("config");
        let made = eawf_layout::process::command("mkfifo")
            .arg(&fifo)
            .stdin(std::process::Stdio::null())
            .status()?;
        assert!(made.success());
        let args = [
            "config".as_ref(),
            "--file".as_ref(),
            fifo.as_os_str(),
            "--list".as_ref(),
        ];

        let refused = within(dir.path(), &args, Duration::from_secs(1), Stdio::null());

        assert!(
            matches!(
                &refused,
                Err(super::GitError::TimedOut { command, seconds: 1, gone: true }) if command.starts_with("config --file")
            ),
            "{refused:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_git_call_killed_at_its_limit_leaves_no_child() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let pid = dir.path().join("pid");
        let alias = format!(
            "alias.hang=!sleep 600 & echo $! > '{}'; wait",
            pid.display()
        );

        let refused = within(
            dir.path(),
            &["-c", &alias, "hang"],
            Duration::from_secs(2),
            Stdio::null(),
        );

        assert!(
            matches!(refused, Err(GitError::TimedOut { .. })),
            "{refused:?}"
        );
        let pid = std::fs::read_to_string(&pid)?;
        let alive = eawf_layout::process::command("ps")
            .args(["-o", "pid=", "-p", pid.trim()])
            .stdin(std::process::Stdio::null())
            .output()?;
        assert!(alive.stdout.is_empty(), "the child {pid} of git lives on");
        Ok(())
    }

    #[test]
    fn a_bounded_git_call_gives_its_whole_output_and_status() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let limit = Duration::from_secs(60);

        let listed = within(dir.path(), &["help", "--all"], limit, Stdio::null())?;
        assert!(listed.status.success(), "{listed:?}");
        assert!(!listed.stdout.is_empty());
        let failed = within(dir.path(), &["no-such-command"], limit, Stdio::null())?;
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(!failed.stderr.is_empty());
        Ok(())
    }
}
