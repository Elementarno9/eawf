//! Keeps the standard streams of this process out of a child it starts.
//!
//! The standard library starts every Windows child with handle
//! inheritance on, so a child receives every inheritable handle of this
//! process, not only the streams its command names. The standard streams
//! this process received from its own parent are inheritable, and a
//! long-lived child that holds a copy of a pipe end keeps that pipe open
//! after this process exits: whoever reads the other end never sees end of
//! file.

use std::io;
use std::os::windows::io::AsRawHandle as _;

use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};

/// The standard input, output and error of this process, made
/// uninheritable while the guard lives and given back their earlier flags
/// when it drops.
///
/// Hold it around the one spawn that starts a long-lived process and drop
/// it right after. The inheritance flag belongs to the handle, which the
/// whole process shares, so while the guard lives no child started by any
/// thread inherits these streams through the flag, and two guards whose
/// lifetimes overlap restore each other's state wrongly: never hold two at
/// once. A child whose command names a stream as inherited still receives
/// it, because the standard library duplicates that handle for the child.
#[derive(Debug)]
#[must_use = "the streams are inheritable again as soon as the guard drops"]
pub struct StdStreamsUninherited {
    /// Each stream whose inheritance flag was set, in the order cleared.
    cleared: Vec<HANDLE>,
}

impl StdStreamsUninherited {
    /// Clears the inheritance flag on the standard input, output and
    /// error of this process.
    ///
    /// A stream that is absent, or whose handle the system does not
    /// recognise, holds nothing a child could inherit and is left alone.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when a flag cannot be cleared;
    /// the flags cleared before it are set again first.
    pub fn hold() -> io::Result<Self> {
        let streams = [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ];
        let mut guard = Self {
            cleared: Vec::with_capacity(streams.len()),
        };
        for stream in streams {
            let handle: HANDLE = stream;
            if guard.cleared.contains(&handle) {
                continue;
            }
            if inherit_flag(handle) != Some(true) {
                continue;
            }
            set_inherit_flag(handle, false)?;
            guard.cleared.push(handle);
        }
        Ok(guard)
    }
}

impl Drop for StdStreamsUninherited {
    fn drop(&mut self) {
        for &handle in self.cleared.iter().rev() {
            // Nothing to report from a destructor: a stream that stays
            // uninheritable only stops a later child from inheriting it.
            let _ = set_inherit_flag(handle, true);
        }
    }
}

/// Returns whether `handle` is inheritable, or `None` when it is null,
/// invalid or not a handle the system recognises.
#[allow(unsafe_code)]
fn inherit_flag(handle: HANDLE) -> Option<bool> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut flags = 0u32;
    // SAFETY: GetHandleInformation reads the handle table entry of
    // `handle`, failing for a value that names none, and writes one u32
    // into `flags`, which this frame owns.
    if unsafe { GetHandleInformation(handle, &raw mut flags) } == 0 {
        return None;
    }
    Some(flags & HANDLE_FLAG_INHERIT != 0)
}

/// Sets or clears the inheritance flag of `handle`, leaving its other
/// flags as they are.
///
/// # Errors
///
/// Returns the operating system error when the system refuses the change.
#[allow(unsafe_code)]
fn set_inherit_flag(handle: HANDLE, inherit: bool) -> io::Result<()> {
    let flags = if inherit { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: SetHandleInformation changes only the masked flag of the
    // handle table entry of `handle` and touches no memory of this process.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::HANDLE;

    use super::{StdStreamsUninherited, inherit_flag, set_inherit_flag};

    /// One test, not two: both change the process-wide flag of stderr.
    #[test]
    fn std_streams_uninherited_clears_the_flag_while_held_and_restores_it_on_drop() -> io::Result<()>
    {
        let stderr: HANDLE = io::stderr().as_raw_handle();
        let original = inherit_flag(stderr).ok_or_else(|| io::Error::other("no stderr handle"))?;

        set_inherit_flag(stderr, true)?;
        let guard = StdStreamsUninherited::hold()?;
        let held = inherit_flag(stderr);
        let others = [
            inherit_flag(io::stdin().as_raw_handle()),
            inherit_flag(io::stdout().as_raw_handle()),
        ];
        drop(guard);
        let restored = inherit_flag(stderr);

        set_inherit_flag(stderr, false)?;
        drop(StdStreamsUninherited::hold()?);
        let untouched = inherit_flag(stderr);
        set_inherit_flag(stderr, original)?;

        assert_eq!(held, Some(false), "stderr stayed inheritable in the guard");
        assert!(
            others.iter().all(|flag| *flag != Some(true)),
            "stdin or stdout stayed inheritable in the guard: {others:?}"
        );
        assert_eq!(restored, Some(true), "stderr was not inheritable again");
        assert_eq!(untouched, Some(false), "the guard made stderr inheritable");
        Ok(())
    }
}
