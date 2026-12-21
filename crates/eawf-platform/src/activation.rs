//! The listening socket a service manager hands to the hub it starts on
//! the first connection: systemd passes it as descriptor 3 and names it
//! with `LISTEN_FDS` and `LISTEN_PID`, launchd hands it over through
//! `launch_activate_socket`.
//!
//! `LISTEN_PID` and `LISTEN_FDS` stay in the environment: a child of the
//! hub sees a `LISTEN_PID` that is not its own and ignores them, and the
//! adopted descriptor is marked close-on-exec so no child inherits the
//! socket.
#![cfg(unix)]

use std::io;
use std::mem;
use std::os::fd::{FromRawFd as _, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

/// The first descriptor systemd passes; the hub's socket unit passes one.
const LISTEN_FDS_START: RawFd = 3;

/// Set by the first [`take_listener`], so the passed descriptor gets one
/// owner however often the function is called.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// Why a socket the service manager passed cannot be served.
#[derive(Debug, thiserror::Error)]
pub enum ActivationError {
    /// `LISTEN_PID` names this process and `LISTEN_FDS` is no count.
    #[error("LISTEN_FDS={0:?} is not a descriptor count")]
    BadCount(String),
    /// The service manager passed more than the one socket the hub's unit
    /// declares.
    #[error("the service manager passed {0} sockets; the hub listens on one")]
    Count(usize),
    /// The passed descriptor is not a listening Unix domain socket, as for
    /// a unit whose `ListenStream=` names a port.
    #[error("descriptor {0} from the service manager is not a listening Unix socket")]
    NotUnixListener(RawFd),
    /// The passed descriptor cannot be inspected or marked close-on-exec.
    #[error("descriptor {fd} from the service manager: {source}")]
    Io {
        /// The descriptor.
        fd: RawFd,
        /// The system's error.
        source: io::Error,
    },
    /// launchd manages this process but refused to hand over the socket.
    #[error("launchd refused the hub's socket: {0}")]
    Launchd(io::Error),
}

/// Takes the listening socket the service manager passed to this process:
/// systemd's when `LISTEN_PID` equals this process id, else, on macOS,
/// launchd's. Returns `None` when neither passed one, as for a hub run in
/// the foreground, and on every call after the first.
///
/// # Errors
///
/// Returns [`ActivationError::BadCount`] for a `LISTEN_FDS` that is not a
/// number, [`ActivationError::Count`] for more than one socket,
/// [`ActivationError::NotUnixListener`] for a descriptor that is not a
/// listening Unix socket, [`ActivationError::Io`] when it cannot be
/// inspected and [`ActivationError::Launchd`] when launchd refuses.
pub fn take_listener() -> Result<Option<OwnedFd>, ActivationError> {
    if TAKEN.swap(true, Ordering::SeqCst) {
        return Ok(None);
    }
    let count = systemd_count(
        std::env::var("LISTEN_PID").ok().as_deref(),
        std::env::var("LISTEN_FDS").ok().as_deref(),
        std::process::id(),
    )?;
    if let Some(count) = count {
        return match count {
            0 => Ok(None),
            1 => adopt(LISTEN_FDS_START).map(Some),
            more => Err(ActivationError::Count(more)),
        };
    }
    #[cfg(target_os = "macos")]
    return launchd::take();
    #[cfg(not(target_os = "macos"))]
    Ok(None)
}

/// Returns the count of `listen_fds` when `listen_pid` is `own_pid`;
/// `None` when `listen_pid` is unset, no number or another process's, so
/// a variable inherited from an activated parent is ignored.
fn systemd_count(
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    own_pid: u32,
) -> Result<Option<usize>, ActivationError> {
    if listen_pid.and_then(|pid| pid.parse::<u32>().ok()) != Some(own_pid) {
        return Ok(None);
    }
    let count = listen_fds.unwrap_or_default();
    count
        .parse()
        .map(Some)
        .map_err(|_| ActivationError::BadCount(count.to_owned()))
}

/// Checks that `fd` is a listening Unix domain socket, marks it
/// close-on-exec and takes ownership of it.
///
/// Called once per process, for a descriptor the service manager opened
/// before exec and nothing in this process owns.
#[allow(unsafe_code)]
fn adopt(fd: RawFd) -> Result<OwnedFd, ActivationError> {
    let io_error = |source| ActivationError::Io { fd, source };
    // SAFETY: sockaddr_storage is plain data for which all zero bytes are
    // a valid value.
    let mut address: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length =
        libc::socklen_t::try_from(mem::size_of::<libc::sockaddr_storage>()).unwrap_or(0);
    // SAFETY: getsockname writes at most `length` bytes into `address`,
    // which this frame owns and which is large enough for any family.
    if unsafe { libc::getsockname(fd, (&raw mut address).cast(), &raw mut length) } != 0 {
        let error = io::Error::last_os_error();
        return Err(if error.raw_os_error() == Some(libc::ENOTSOCK) {
            ActivationError::NotUnixListener(fd)
        } else {
            io_error(error)
        });
    }
    if libc::c_int::from(address.ss_family) != libc::AF_UNIX {
        return Err(ActivationError::NotUnixListener(fd));
    }
    #[cfg(target_os = "macos")]
    let listening = unconnected_stream(fd);
    #[cfg(not(target_os = "macos"))]
    let listening = accepts_connections(fd);
    if !listening.map_err(io_error)? {
        return Err(ActivationError::NotUnixListener(fd));
    }
    // SAFETY: F_SETFD only changes the descriptor flags of `fd`.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    // SAFETY: `fd` is open (the calls above succeeded on it) and, as the
    // service manager's descriptor taken once per process, owned by
    // nothing else here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Reads one `SOL_SOCKET` option of the socket `fd` as an integer.
#[allow(unsafe_code)]
fn socket_option(fd: RawFd, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut length = libc::socklen_t::try_from(mem::size_of::<libc::c_int>()).unwrap_or(0);
    // SAFETY: getsockopt writes at most `length` bytes into `value`, which
    // this frame owns, and the new length into `length`.
    let status = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut length,
        )
    };
    if status == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether the socket `fd` has had `listen` called, as `SO_ACCEPTCONN`
/// reports it. macOS defines the constant but its `getsockopt` refuses
/// it with `ENOPROTOOPT`, so it uses [`unconnected_stream`] instead.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn accepts_connections(fd: RawFd) -> io::Result<bool> {
    socket_option(fd, libc::SO_ACCEPTCONN).map(|listening| listening != 0)
}

/// Whether the socket `fd` is a stream socket with no peer, the state of
/// a listening socket; the macOS stand-in for [`accepts_connections`].
/// It also holds for a stream socket bound but not yet listening, which
/// no service manager passes: launchd listens on every socket of a
/// `Sockets` entry before it starts the job.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[allow(unsafe_code)]
fn unconnected_stream(fd: RawFd) -> io::Result<bool> {
    if socket_option(fd, libc::SO_TYPE)? != libc::SOCK_STREAM {
        return Ok(false);
    }
    // SAFETY: sockaddr_storage is plain data for which all zero bytes are
    // a valid value.
    let mut peer: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length =
        libc::socklen_t::try_from(mem::size_of::<libc::sockaddr_storage>()).unwrap_or(0);
    // SAFETY: getpeername writes at most `length` bytes into `peer`, which
    // this frame owns and which is large enough for any family.
    if unsafe { libc::getpeername(fd, (&raw mut peer).cast(), &raw mut length) } == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENOTCONN) {
        Ok(true)
    } else {
        Err(error)
    }
}

#[cfg(target_os = "macos")]
mod launchd {
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{FromRawFd as _, OwnedFd};

    use super::{ActivationError, adopt};
    use crate::supervisor::LAUNCHD_SOCKET_KEY;

    // launch_activate_socket is in libSystem, which every macOS binary
    // links; the libc crate does not declare it.
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const libc::c_char,
            fds: *mut *mut libc::c_int,
            cnt: *mut libc::size_t,
        ) -> libc::c_int;
    }

    /// Takes the socket of the agent's [`LAUNCHD_SOCKET_KEY`] entry;
    /// `None` when launchd does not manage this process or its agent has
    /// no such entry.
    #[allow(unsafe_code)]
    pub(super) fn take() -> Result<Option<OwnedFd>, ActivationError> {
        let name = CString::new(LAUNCHD_SOCKET_KEY)
            .map_err(|error| ActivationError::Launchd(io::Error::other(error)))?;
        let mut fds: *mut libc::c_int = std::ptr::null_mut();
        let mut count: libc::size_t = 0;
        // SAFETY: `name` is a NUL-terminated string that outlives the
        // call; launchd stores a malloc'd array and its length into the
        // two out pointers, which this frame owns.
        let status = unsafe { launch_activate_socket(name.as_ptr(), &raw mut fds, &raw mut count) };
        match status {
            0 => {}
            libc::ESRCH | libc::ENOENT => return Ok(None),
            code => return Err(ActivationError::Launchd(io::Error::from_raw_os_error(code))),
        }
        if fds.is_null() {
            return Ok(None);
        }
        // SAFETY: on success a non-null `fds` points to `count`
        // descriptors that launchd opened for this process.
        let passed: Vec<libc::c_int> = unsafe { std::slice::from_raw_parts(fds, count) }.to_vec();
        // SAFETY: launchd allocated the array with malloc and hands its
        // ownership to the caller.
        unsafe { libc::free(fds.cast()) };
        match passed.as_slice() {
            [] => Ok(None),
            [fd] => adopt(*fd).map(Some),
            _ => {
                for fd in &passed {
                    // SAFETY: each descriptor was opened for this process
                    // and nothing else owns it; dropping closes it.
                    drop(unsafe { OwnedFd::from_raw_fd(*fd) });
                }
                Err(ActivationError::Count(passed.len()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::mem;
    use std::net::{Ipv4Addr, TcpListener};
    use std::os::fd::{AsRawFd as _, IntoRawFd as _, RawFd};
    use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};

    use super::{ActivationError, accepts_connections, adopt, systemd_count, unconnected_stream};

    /// Runs [`adopt`] on a descriptor another owner keeps, expecting a
    /// refusal; a wrong success is forgotten so the owner closes it once.
    fn refusal(fd: RawFd) -> Option<ActivationError> {
        match adopt(fd) {
            Ok(owned) => {
                mem::forget(owned);
                None
            }
            Err(error) => Some(error),
        }
    }

    #[test]
    fn systemd_count_ignores_unset_foreign_or_unreadable_pid() {
        assert!(matches!(systemd_count(None, Some("1"), 7), Ok(None)));
        assert!(matches!(systemd_count(Some("8"), Some("1"), 7), Ok(None)));
        assert!(matches!(
            systemd_count(Some("seven"), Some("1"), 7),
            Ok(None)
        ));
        assert!(matches!(systemd_count(Some(""), Some("1"), 7), Ok(None)));
    }

    #[test]
    fn systemd_count_reads_listen_fds_for_own_pid() {
        assert!(matches!(
            systemd_count(Some("7"), Some("0"), 7),
            Ok(Some(0))
        ));
        assert!(matches!(
            systemd_count(Some("7"), Some("1"), 7),
            Ok(Some(1))
        ));
        assert!(matches!(
            systemd_count(Some("7"), Some("2"), 7),
            Ok(Some(2))
        ));
    }

    #[test]
    fn systemd_count_refuses_a_count_that_is_no_number() {
        assert!(matches!(
            systemd_count(Some("7"), Some("one"), 7),
            Err(ActivationError::BadCount(count)) if count == "one"
        ));
        assert!(matches!(
            systemd_count(Some("7"), Some("-1"), 7),
            Err(ActivationError::BadCount(_))
        ));
        assert!(matches!(
            systemd_count(Some("7"), None, 7),
            Err(ActivationError::BadCount(count)) if count.is_empty()
        ));
    }

    #[test]
    #[allow(unsafe_code)]
    fn adopt_takes_a_listening_unix_socket_and_marks_it_close_on_exec() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("eawf-adopt-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let fd = UnixListener::bind(&path)?.into_raw_fd();
        // SAFETY: F_SETFD only changes the descriptor flags of `fd`, which
        // this test owns.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
        let adopted = adopt(fd);
        fs::remove_file(&path)?;
        let owned = adopted.map_err(io::Error::other)?;
        // SAFETY: F_GETFD only reads the descriptor flags of `owned`.
        let flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        Ok(())
    }

    #[test]
    fn adopt_refuses_a_connected_unix_socket() -> io::Result<()> {
        let (one, _other) = UnixStream::pair()?;
        let fd = one.as_raw_fd();
        assert!(matches!(refusal(fd), Some(ActivationError::NotUnixListener(got)) if got == fd));
        Ok(())
    }

    #[test]
    fn adopt_refuses_a_tcp_listener() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        assert!(matches!(
            refusal(listener.as_raw_fd()),
            Some(ActivationError::NotUnixListener(_))
        ));
        Ok(())
    }

    #[test]
    fn adopt_refuses_a_file() -> io::Result<()> {
        let file = fs::File::open(std::env::current_exe()?)?;
        assert!(matches!(
            refusal(file.as_raw_fd()),
            Some(ActivationError::NotUnixListener(_))
        ));
        Ok(())
    }

    #[test]
    fn adopt_reports_a_closed_descriptor() {
        assert!(matches!(
            refusal(-1),
            Some(ActivationError::Io { fd: -1, .. })
        ));
    }

    #[test]
    fn adopt_refuses_a_unix_datagram_socket() -> io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        assert!(matches!(
            refusal(socket.as_raw_fd()),
            Some(ActivationError::NotUnixListener(_))
        ));
        Ok(())
    }

    /// A predicate deciding whether a socket listens.
    type Predicate = fn(RawFd) -> io::Result<bool>;

    /// The listening predicates the host can run: the macOS one on every
    /// Unix, and `SO_ACCEPTCONN` off macOS, whose `getsockopt` refuses it.
    fn predicates() -> Vec<Predicate> {
        let mut host: Vec<Predicate> = vec![unconnected_stream];
        #[cfg(not(target_os = "macos"))]
        host.push(accepts_connections);
        host
    }

    #[test]
    fn listening_predicates_hold_for_a_listening_unix_socket() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("eawf-listen-{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        fs::remove_file(&path)?;
        for listening in predicates() {
            assert!(listening(listener.as_raw_fd())?);
        }
        Ok(())
    }

    #[test]
    fn listening_predicates_fail_for_connected_and_datagram_sockets() -> io::Result<()> {
        let (one, _other) = UnixStream::pair()?;
        let datagram = UnixDatagram::unbound()?;
        for listening in predicates() {
            for fd in [one.as_raw_fd(), datagram.as_raw_fd()] {
                assert!(!listening(fd)?);
            }
        }
        Ok(())
    }

    #[test]
    fn listening_predicates_report_a_closed_descriptor() {
        for listening in predicates() {
            assert_eq!(
                listening(-1).map_err(|error| error.raw_os_error()),
                Err(Some(libc::EBADF))
            );
        }
    }
}
