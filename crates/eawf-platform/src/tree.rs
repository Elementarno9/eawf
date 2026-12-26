//! A child process that can be ended together with the processes it started.
//!
//! On Unix the child leads a process group of its own, on Windows it runs
//! in a job object of its own. A process that leaves the group or, on
//! Windows, started before the child was in the job is not reached.

use std::io;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

/// How long the killed processes get to be gone. The system ends a process
/// that waits on a disk only once the disk answers.
const GONE_WITHIN: Duration = Duration::from_secs(10);

/// How often the killed processes are looked for.
const GONE_POLL: Duration = Duration::from_millis(2);

/// A child process and the processes it started. On Unix dropping it ends
/// none of them. On Windows that ends all, and so does the end of the process
/// that holds it.
#[derive(Debug)]
pub struct ProcessTree {
    child: Child,
    #[cfg(windows)]
    job: crate::windows::job::Job,
}

impl ProcessTree {
    /// Starts `command` as the root of a tree of its own.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the program cannot be
    /// started or, on Windows, its job cannot be set up; it does not run
    /// then.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            std::os::unix::process::CommandExt::process_group(command, 0);
            Ok(Self {
                child: command.spawn()?,
            })
        }
        #[cfg(windows)]
        {
            let job = crate::windows::job::Job::new()?;
            let mut child = command.spawn()?;
            if let Err(error) = job.assign(&child) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            Ok(Self { child, job })
        }
    }

    /// Returns the root of the tree.
    pub const fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Ends every process of the tree and waits until none is left. The
    /// caller must not have waited for the root before: its id, which names
    /// the group on Unix, could be another process's by then.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the processes cannot be
    /// ended, and [`io::ErrorKind::TimedOut`] when one is still there after
    /// 10 seconds.
    pub fn kill(mut self) -> io::Result<()> {
        let deadline = Instant::now() + GONE_WITHIN;
        self.end(deadline)?;
        self.gone(deadline.saturating_duration_since(Instant::now()))
    }

    /// Waits for at most `limit` until no process of the tree is left.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the processes cannot be
    /// looked for, and [`io::ErrorKind::TimedOut`] when one is still there
    /// after `limit`, the root among them.
    fn gone(&mut self, limit: Duration) -> io::Result<()> {
        let deadline = Instant::now() + limit;
        while self.child.try_wait()?.is_none() || self.is_alive()? {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(GONE_POLL);
        }
        Ok(())
    }

    /// Linux kills a group as a whole, and no process of it can start another
    /// one after that.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn end(&self, _deadline: Instant) -> io::Result<()> {
        signal_group(self.child.id(), libc::SIGKILL).map(drop)
    }

    /// macOS can miss a process that is started just then, so the signal is
    /// sent until none is left that can take it. The root is not waited for
    /// before that, so the id stays that of this group.
    #[cfg(target_os = "macos")]
    fn end(&self, deadline: Instant) -> io::Result<()> {
        while signal_group(self.child.id(), libc::SIGKILL)? == Group::Lives {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(GONE_POLL);
        }
        Ok(())
    }

    #[cfg(unix)]
    fn is_alive(&self) -> io::Result<bool> {
        Ok(signal_group(self.child.id(), 0)? != Group::Gone)
    }

    #[cfg(windows)]
    fn end(&self, _deadline: Instant) -> io::Result<()> {
        self.job.terminate()
    }

    #[cfg(windows)]
    fn is_alive(&self) -> io::Result<bool> {
        Ok(self.job.active_processes()? > 0)
    }
}

/// What a process group holds.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    /// A process, on Linux perhaps only ones that ended.
    Lives,
    /// Only processes that ended and are not waited for yet.
    #[cfg(target_os = "macos")]
    Ended,
    /// None.
    Gone,
}

/// Sends `signal` to every process of the group `leader` leads; the signal
/// 0 only looks for them.
///
/// Returns what the group holds.
///
/// # Errors
///
/// Returns the operating system error other than a group that is gone.
#[cfg(unix)]
#[allow(unsafe_code)]
fn signal_group(leader: u32, signal: libc::c_int) -> io::Result<Group> {
    let group = libc::pid_t::try_from(leader).map_err(io::Error::other)?;
    // SAFETY: killpg takes plain values and touches no memory of this
    // process.
    if unsafe { libc::killpg(group, signal) } == 0 {
        return Ok(Group::Lives);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(Group::Gone),
        // macOS refuses the signal for a group whose processes all ended
        // and are not waited for yet.
        #[cfg(target_os = "macos")]
        Some(libc::EPERM) => Ok(Group::Ended),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read as _};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::ProcessTree;

    /// A program that starts another one, which holds its output for a
    /// minute, and waits for it.
    fn parent() -> Command {
        #[cfg(unix)]
        let (program, args) = ("sh", ["-c", "echo started; sleep 60 & wait"]);
        #[cfg(windows)]
        let (program, args) = ("cmd.exe", ["/c", "echo started& ping -n 60 127.0.0.1"]);
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        command
    }

    #[test]
    fn kill_ends_the_processes_the_child_started() -> io::Result<()> {
        let started = Instant::now();
        let mut tree = ProcessTree::spawn(&mut parent())?;
        let mut output = tree.child().stdout.take().ok_or(io::ErrorKind::Other)?;
        output.read_exact(&mut [0; 7])?;

        tree.kill()?;

        // The output ends once no process holds it.
        output.read_to_end(&mut Vec::new())?;
        assert!(started.elapsed() < Duration::from_secs(30));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_dropped_tree_ends_with_the_processes_the_child_started() -> io::Result<()> {
        let started = Instant::now();
        let mut tree = ProcessTree::spawn(&mut parent())?;
        let mut output = tree.child().stdout.take().ok_or(io::ErrorKind::Other)?;
        output.read_exact(&mut [0; 7])?;

        drop(tree);

        output.read_to_end(&mut Vec::new())?;
        assert!(started.elapsed() < Duration::from_secs(30));
        Ok(())
    }

    /// A process that waits on a disk outlives the kill; one that was not
    /// killed stands for it.
    #[test]
    fn a_root_that_does_not_end_is_waited_for_no_longer_than_the_limit() -> io::Result<()> {
        let started = Instant::now();
        let mut tree = ProcessTree::spawn(&mut parent())?;

        let waited = tree.gone(Duration::from_millis(50));

        assert_eq!(
            waited.err().map(|error| error.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        tree.kill()
    }

    #[test]
    fn kill_of_a_tree_that_ended_is_no_error() -> io::Result<()> {
        let mut command = Command::new(if cfg!(windows) { "cmd.exe" } else { "true" });
        if cfg!(windows) {
            command.args(["/c", "exit"]);
        }
        let mut tree = ProcessTree::spawn(command.stdin(Stdio::null()).stdout(Stdio::piped()))?;
        let mut output = tree.child().stdout.take().ok_or(io::ErrorKind::Other)?;
        output.read_to_end(&mut Vec::new())?;
        tree.kill()
    }

    #[test]
    fn spawn_of_a_missing_program_is_refused() {
        let spawned = ProcessTree::spawn(&mut Command::new("eawf-no-such-program"));
        assert_eq!(
            spawned.err().map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
    }
}
