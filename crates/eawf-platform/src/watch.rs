//! One file-watch instance over directories, read without blocking.
//!
//! On Linux a [`Watcher`] is one inotify instance: every watched directory
//! adds a watch to it, never another instance, because the kernel allows
//! only 128 instances for all processes of a user. Its descriptor is
//! non-blocking, so an async runtime can wait for it to become readable and
//! then call [`Watcher::read_events`].
//!
//! Other hosts have no watcher: [`Watcher::new`] answers
//! [`io::ErrorKind::Unsupported`] and callers keep their data fresh by
//! polling instead.

use std::ffi::OsString;

/// One watched directory of a [`Watcher`]. Watching the same directory
/// twice gives the same id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WatchId(i32);

/// A change reported by [`Watcher::read_events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// An entry of a watched directory was created, deleted, moved in or
    /// out, or closed after a write.
    Entry {
        /// The directory the entry is in.
        watch: WatchId,
        /// The entry's file name.
        name: OsString,
    },
    /// The watch ended: its directory was deleted or unmounted, or the
    /// watch was removed. The id is void from here on.
    Gone(WatchId),
    /// The kernel's event queue overflowed and events were lost: any
    /// watched directory may have changed.
    Overflow,
}

#[cfg(target_os = "linux")]
pub use linux::Watcher;

#[cfg(not(target_os = "linux"))]
pub use unsupported::Watcher;

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, OsString};
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::Path;

    use super::{Event, WatchId};

    /// The entry changes a watch reports. `IN_ONLYDIR` refuses a path that
    /// is not a directory; the kernel adds `IN_IGNORED` and `IN_Q_OVERFLOW`
    /// on its own.
    const MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_CLOSE_WRITE
        | libc::IN_ONLYDIR;

    /// The fixed part of each event record: watch, mask, cookie, name
    /// length.
    const HEADER: usize = size_of::<libc::inotify_event>();

    /// Bytes read at once: room for at least one event with the longest
    /// file name (255 bytes plus its terminator).
    const READ_BYTES: usize = 4096;

    /// One inotify instance, opened non-blocking and closed on exec.
    #[derive(Debug)]
    pub struct Watcher {
        fd: OwnedFd,
    }

    impl Watcher {
        /// Opens a new inotify instance.
        ///
        /// # Errors
        ///
        /// Returns the operating system error, for example when the user
        /// already holds `fs.inotify.max_user_instances` instances.
        #[allow(unsafe_code)]
        pub fn new() -> io::Result<Self> {
            // SAFETY: inotify_init1 takes only flags and returns a new
            // descriptor or -1; it touches no memory of this process.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` was just returned open by inotify_init1 and
            // nothing else owns it.
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }

        /// Watches the entries of the directory `dir` and returns the
        /// watch's id; the directory itself is not followed into
        /// subdirectories.
        ///
        /// # Errors
        ///
        /// Returns [`io::ErrorKind::InvalidInput`] when the path holds a
        /// NUL byte, [`io::ErrorKind::NotFound`] when it does not exist,
        /// [`io::ErrorKind::NotADirectory`] when it is not a directory, and
        /// the operating system error otherwise, for example `ENOSPC` past
        /// `fs.inotify.max_user_watches`.
        #[allow(unsafe_code)]
        pub fn add_dir(&self, dir: &Path) -> io::Result<WatchId> {
            let path = CString::new(dir.as_os_str().as_bytes())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            // SAFETY: `path` is a NUL-terminated string this frame owns
            // and which outlives the call; the kernel only reads it.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), MASK) };
            if wd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(WatchId(wd))
        }

        /// Removes the watch `id`. Its [`Event::Gone`] follows from
        /// [`Watcher::read_events`].
        ///
        /// # Errors
        ///
        /// Returns [`io::ErrorKind::InvalidInput`] (`EINVAL`) when the
        /// watch has already ended.
        #[allow(unsafe_code)]
        pub fn remove(&self, id: WatchId) -> io::Result<()> {
            // SAFETY: inotify_rm_watch takes two integers and touches no
            // memory of this process.
            if unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), id.0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Reads the events queued now, never waiting.
        ///
        /// Returns at least one event; more may stay queued, so a caller
        /// reads again until [`io::ErrorKind::WouldBlock`].
        ///
        /// # Errors
        ///
        /// Returns [`io::ErrorKind::WouldBlock`] when no event is queued,
        /// and the operating system error when the read fails.
        #[allow(unsafe_code)]
        pub fn read_events(&self) -> io::Result<Vec<Event>> {
            let mut buffer = [0_u8; READ_BYTES];
            // SAFETY: read writes at most `buffer.len()` bytes into
            // `buffer`, which this frame owns and which outlives the call.
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            let Ok(read) = usize::try_from(read) else {
                return Err(io::Error::last_os_error());
            };
            Ok(parse(buffer.get(..read).unwrap_or_default()))
        }
    }

    impl AsFd for Watcher {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }
    }

    impl AsRawFd for Watcher {
        fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    /// Splits the bytes of one read into events. The kernel writes only
    /// whole records, so a truncated tail cannot occur; one is dropped.
    fn parse(mut bytes: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some((header, rest)) = bytes.split_first_chunk::<HEADER>() {
            let [w0, w1, w2, w3, m0, m1, m2, m3, _, _, _, _, l0, l1, l2, l3] = *header;
            let wd = i32::from_ne_bytes([w0, w1, w2, w3]);
            let mask = u32::from_ne_bytes([m0, m1, m2, m3]);
            let len = usize::try_from(u32::from_ne_bytes([l0, l1, l2, l3])).unwrap_or(usize::MAX);
            let Some(name) = rest.get(..len) else {
                break;
            };
            bytes = rest.get(len..).unwrap_or_default();
            let watch = WatchId(wd);
            if mask & libc::IN_Q_OVERFLOW != 0 {
                events.push(Event::Overflow);
            } else if mask & libc::IN_IGNORED != 0 {
                events.push(Event::Gone(watch));
            } else {
                // The name is padded with NUL bytes to an aligned length.
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                if end > 0 {
                    events.push(Event::Entry {
                        watch,
                        name: OsString::from_vec(name.get(..end).unwrap_or_default().to_vec()),
                    });
                }
            }
        }
        events
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::OsString;

        use super::{Event, HEADER, WatchId, parse};

        fn record(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
            let padded = name.len().next_multiple_of(HEADER);
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&wd.to_ne_bytes());
            bytes.extend_from_slice(&mask.to_ne_bytes());
            bytes.extend_from_slice(&0_u32.to_ne_bytes());
            bytes.extend_from_slice(&u32::try_from(padded).unwrap_or(0).to_ne_bytes());
            bytes.extend_from_slice(name);
            bytes.resize(bytes.len() + padded - name.len(), 0);
            bytes
        }

        #[test]
        fn parse_reads_entries_gone_and_overflow_in_order() {
            let mut bytes = record(3, libc::IN_MOVED_TO, b"HEAD");
            bytes.extend(record(3, libc::IN_IGNORED, b""));
            bytes.extend(record(-1, libc::IN_Q_OVERFLOW, b""));
            assert_eq!(
                parse(&bytes),
                [
                    Event::Entry {
                        watch: WatchId(3),
                        name: OsString::from("HEAD"),
                    },
                    Event::Gone(WatchId(3)),
                    Event::Overflow,
                ]
            );
        }

        #[test]
        fn parse_drops_a_truncated_tail_and_nameless_entries() {
            let mut bytes = record(4, libc::IN_CREATE, b"");
            let whole = record(5, libc::IN_CREATE, b"packed-refs");
            bytes.extend_from_slice(&whole[..whole.len() - 1]);
            assert_eq!(parse(&bytes), []);
            assert_eq!(parse(&[]), []);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod unsupported {
    use std::convert::Infallible;
    use std::io;
    use std::path::Path;

    use super::{Event, WatchId};

    /// No watcher exists on this host; see the module documentation.
    #[derive(Debug)]
    pub struct Watcher {
        never: Infallible,
    }

    impl Watcher {
        /// Always fails: this host has no watcher.
        ///
        /// # Errors
        ///
        /// Returns [`io::ErrorKind::Unsupported`].
        pub fn new() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no file watcher on this host; poll instead",
            ))
        }

        /// Never called: no [`Watcher`] exists on this host.
        ///
        /// # Errors
        ///
        /// None.
        pub fn add_dir(&self, _dir: &Path) -> io::Result<WatchId> {
            match self.never {}
        }

        /// Never called: no [`Watcher`] exists on this host.
        ///
        /// # Errors
        ///
        /// None.
        pub fn remove(&self, _id: WatchId) -> io::Result<()> {
            match self.never {}
        }

        /// Never called: no [`Watcher`] exists on this host.
        ///
        /// # Errors
        ///
        /// None.
        pub fn read_events(&self) -> io::Result<Vec<Event>> {
            match self.never {}
        }
    }
}
