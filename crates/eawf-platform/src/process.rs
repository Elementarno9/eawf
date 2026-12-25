//! Facts and limits of the current process that only a libc call reads or
//! sets, on Linux a handle on another process, and on macOS what a program it
//! starts inherits.
//!
//! `rlim_t` and `uid_t` are 64 and 32 bits wide on every Unix target eawf
//! builds for (Linux with glibc or musl, macOS), so the safe signatures use
//! `u64` and `u32`.

use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};

/// Returns the effective user id of the current process.
#[must_use]
#[allow(unsafe_code)]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no argument, always succeeds and touches no
    // memory of this process.
    unsafe { libc::geteuid() }
}

/// Raises the soft limit on open files to `min(hard, target)`, never
/// lowering it, and returns the soft limit in force afterwards.
///
/// `target` is the soft limit wanted; the hard limit caps it because an
/// unprivileged process cannot raise the hard limit.
///
/// # Errors
///
/// Returns the operating system error when the limits cannot be read or
/// the new soft limit is refused, for example by a macOS kernel whose
/// per-process maximum lies below `target`.
#[allow(unsafe_code)]
pub fn raise_open_files_limit(target: u64) -> io::Result<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one rlimit into `limit`, which this frame
    // owns and which outlives the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let wanted = limit.rlim_max.min(target);
    if wanted <= limit.rlim_cur {
        return Ok(limit.rlim_cur);
    }
    limit.rlim_cur = wanted;
    // SAFETY: setrlimit only reads `limit`, which this frame owns and which
    // outlives the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wanted)
}

/// The most descriptors [`inherit_only_streams`] goes through, where the
/// limit on open files is higher or there is none. The system hands out the
/// lowest free one, so one above it needs as many open at once.
#[cfg(any(target_os = "macos", all(test, unix)))]
const DESCRIPTORS_MAX: libc::rlim_t = 1 << 16;

/// Makes the program `command` starts inherit its three standard streams and
/// no other open file of this process.
///
/// macOS has no call that makes a pipe closed on exec from the start: the
/// standard library makes it and then sets that. A program another thread
/// starts in between keeps both ends for as long as it runs, so no end of
/// file comes on the pipe until then.
///
/// # Errors
///
/// Returns the operating system error when the limit on open files cannot
/// be read.
#[cfg(any(target_os = "macos", all(test, unix)))]
#[allow(unsafe_code)]
pub fn inherit_only_streams(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one rlimit into `limit`, which this frame
    // owns and which outlives the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let end =
        libc::c_int::try_from(limit.rlim_cur.min(DESCRIPTORS_MAX)).map_err(io::Error::other)?;
    let keep_streams = move || {
        for descriptor in libc::STDERR_FILENO + 1..end {
            // Not closed: the standard library reports a failed exec over
            // one of them. One that is not open is an error of no concern.
            // SAFETY: fcntl takes these arguments by value and touches no
            // memory of this process.
            unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Ok(())
    };
    // SAFETY: the closure runs in the child between fork and exec, where it
    // calls only fcntl, which is async-signal-safe, and neither allocates nor
    // takes a lock.
    unsafe { command.pre_exec(keep_streams) };
    Ok(())
}

/// One Linux process, held by a pidfd: whatever becomes of its id, the
/// handle never means another process.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct ProcessHandle(OwnedFd);

#[cfg(target_os = "linux")]
impl ProcessHandle {
    /// Opens the process that has the id `pid` now.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for an id no process can
    /// have, and the operating system error otherwise, such as `ESRCH` when
    /// no process has it and `ENOSYS` before Linux 5.3.
    #[allow(unsafe_code)]
    pub fn open(pid: u32) -> io::Result<Self> {
        let pid = libc::pid_t::try_from(pid)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let no_flags: libc::c_uint = 0;
        // SAFETY: pidfd_open takes an id and flags by value and touches no
        // memory of this process.
        let opened = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, no_flags) };
        if opened == -1 {
            return Err(io::Error::last_os_error());
        }
        let descriptor = RawFd::try_from(opened).map_err(io::Error::other)?;
        // SAFETY: the call succeeded, so it returned a new open descriptor
        // that nothing else in this process owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(descriptor) }))
    }

    /// Sends the process SIGTERM.
    ///
    /// # Errors
    ///
    /// Returns the operating system error, `ESRCH` when the process ended.
    #[allow(unsafe_code)]
    pub fn terminate(&self) -> io::Result<()> {
        let no_info: *const libc::siginfo_t = std::ptr::null();
        let no_flags: libc::c_uint = 0;
        // SAFETY: the descriptor is open while `self` lives, and a null
        // `siginfo_t` makes the kernel fill in that of a plain kill.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGTERM,
                no_info,
                no_flags,
            )
        };
        if sent == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::raise_open_files_limit;

    #[cfg(target_os = "linux")]
    #[test]
    fn process_handle_terminates_a_live_child_and_never_a_reaped_one() -> std::io::Result<()> {
        use std::os::unix::process::ExitStatusExt as _;

        let mut child = std::process::Command::new("sleep").arg("600").spawn()?;
        let held = super::ProcessHandle::open(child.id())?;
        held.terminate()?;
        assert_eq!(child.wait()?.signal(), Some(libc::SIGTERM));
        let gone = held.terminate().map_err(|error| error.raw_os_error());
        assert_eq!(gone, Err(Some(libc::ESRCH)));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_handle_opens_no_id_without_a_process() {
        use std::io::ErrorKind;

        for pid in [0, u32::MAX] {
            let refused = super::ProcessHandle::open(pid).map_err(|error| error.kind());
            assert_eq!(refused.err(), Some(ErrorKind::InvalidInput), "{pid}");
        }
        // Linux gives no process an id over 2^22.
        let refused = super::ProcessHandle::open(1 << 30).map_err(|error| error.raw_os_error());
        assert_eq!(refused.err(), Some(Some(libc::ESRCH)));
    }

    /// Opens a pipe that a started program inherits, as one of the standard
    /// library is on macOS for a moment, and a second write end far above it.
    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn inherited_pipe() -> std::io::Result<[std::os::fd::OwnedFd; 3]> {
        use std::io::Error;
        use std::os::fd::{FromRawFd as _, OwnedFd};

        let mut ends = [0; 2];
        // SAFETY: pipe writes two descriptors into `ends`, which this frame
        // owns and which outlives the call.
        if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: the pipe was made just now, so nothing else owns its ends.
        let [read, write] = ends.map(|end| unsafe { OwnedFd::from_raw_fd(end) });
        // SAFETY: fcntl takes these arguments by value and touches no memory
        // of this process.
        let far = unsafe { libc::fcntl(ends[1], libc::F_DUPFD, 200) };
        if far < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: fcntl made this descriptor just now.
        let far = unsafe { OwnedFd::from_raw_fd(far) };
        Ok([read, write, far])
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_inherits_only_its_streams_keeps_no_pipe_open() -> std::io::Result<()> {
        use std::io::{BufRead as _, BufReader, Error, Read as _};
        use std::os::fd::AsRawFd as _;
        use std::process::{Command, Stdio};

        const LOOK: &str = "for fd; do if [ -e /dev/fd/$fd ]; then echo open; else echo shut; fi; done; exec sleep 600";
        for alone in [false, true] {
            let pipe = inherited_pipe()?;
            let mut command = Command::new("sh");
            command
                .args(["-c", LOOK, "sh"])
                .args(pipe.each_ref().map(|end| end.as_raw_fd().to_string()))
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            if alone {
                super::inherit_only_streams(&mut command)?;
            }
            let mut child = command.spawn()?;
            let printed = child.stdout.take().ok_or(Error::other("no output"))?;
            let seen: Vec<_> = BufReader::new(printed)
                .lines()
                .take(3)
                .collect::<Result<_, _>>()?;
            let [read, write, far] = pipe;
            drop((write, far));
            let shut = seen == ["shut"; 3];
            // It would wait for the end of the program otherwise.
            let ended = if shut {
                std::fs::File::from(read).read(&mut [0])?
            } else {
                1
            };
            let lives = child.try_wait()?.is_none();
            child.kill()?;
            child.wait()?;

            if alone {
                assert!(shut, "{seen:?}");
                assert_eq!(ended, 0, "the end of the pipe");
                assert!(lives, "while the program still runs");
            } else {
                assert_eq!(seen, ["open"; 3], "the look finds an open one");
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_cannot_start_still_says_so() -> std::io::Result<()> {
        let mut command = std::process::Command::new("/nowhere/program");
        super::inherit_only_streams(&mut command)?;

        let refused = command.spawn().map_err(|error| error.kind());

        assert_eq!(refused.err(), Some(std::io::ErrorKind::NotFound));
        Ok(())
    }

    #[test]
    fn raise_open_files_limit_never_lowers_the_soft_limit() -> std::io::Result<()> {
        let before = raise_open_files_limit(0)?;
        assert_eq!(raise_open_files_limit(1)?, before);
        Ok(())
    }
}
