//! Facts and limits of the current process that only a libc call reads or
//! sets.
//!
//! `rlim_t` and `uid_t` are 64 and 32 bits wide on every Unix target eawf
//! builds for (Linux with glibc or musl, macOS), so the safe signatures use
//! `u64` and `u32`.

use std::io;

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

#[cfg(test)]
mod tests {
    use super::raise_open_files_limit;

    #[test]
    fn raise_open_files_limit_never_lowers_the_soft_limit() -> std::io::Result<()> {
        let before = raise_open_files_limit(0)?;
        assert_eq!(raise_open_files_limit(1)?, before);
        Ok(())
    }
}
