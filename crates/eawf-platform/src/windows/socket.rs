//! Ending what threads wait for on a socket.

use std::io;
use std::os::windows::io::{AsRawSocket as _, BorrowedSocket};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE};
use windows_sys::Win32::System::IO::CancelIoEx;

/// Cancels every receive and send that a thread of this process waits for on
/// `socket`: the waiting call returns an error. A later call is not
/// cancelled, so shut the socket down first, after which one fails by itself.
///
/// # Errors
///
/// Returns the system's error; a socket nothing waits on is none.
#[allow(unsafe_code)]
pub fn cancel_waits(socket: BorrowedSocket<'_>) -> io::Result<()> {
    let handle = ptr::with_exposed_provenance_mut::<core::ffi::c_void>(
        usize::try_from(socket.as_raw_socket()).map_err(io::Error::other)?,
    );
    let handle: HANDLE = handle;
    // SAFETY: the borrow keeps the socket open for the call, and a null
    // pointer in place of one operation means all of them.
    if unsafe { CancelIoEx(handle, ptr::null()) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == i32::try_from(ERROR_NOT_FOUND).ok() {
        return Ok(());
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::Read as _;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::os::windows::io::AsSocket as _;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use super::cancel_waits;

    /// The peer stays open, so nothing else ends the read.
    #[test]
    fn a_read_that_waits_ends_and_an_idle_socket_is_no_error() -> Result<(), Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let near = TcpStream::connect(listener.local_addr()?)?;
        let (_far, _) = listener.accept()?;
        cancel_waits(near.as_socket())?;

        let near = std::sync::Arc::new(near);
        let reading = std::sync::Arc::clone(&near);
        let (ended, on_ended) = channel();
        std::thread::spawn(move || {
            let mut from = &*reading;
            while matches!(from.read(&mut [0_u8; 1]), Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted)
            {}
            let _ = ended.send(());
        });
        // Lets the read begin.
        std::thread::sleep(Duration::from_millis(200));
        near.shutdown(Shutdown::Both)?;
        cancel_waits(near.as_socket())?;

        on_ended.recv_timeout(Duration::from_secs(10))?;
        Ok(())
    }
}
