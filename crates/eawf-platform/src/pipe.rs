//! The Windows named pipe the hub listens on: the security descriptor that
//! admits the owning user only, the owner check a client runs before its
//! first request, and the Win32 calls around a pipe that Tokio does not
//! make.
//!
//! The descriptor text and the owner check are plain string work and build
//! on every system, so they are tested on every host; the calls need
//! Windows.

#[cfg(windows)]
pub use imp::{client_user_sid, is_busy, protect, wait};

/// Returns the security descriptor, in SDDL, of a hub pipe owned by the
/// user `owner_sid`, such as `S-1-5-21-...`.
///
/// The descriptor names that user as owner and holds a protected DACL with
/// one entry: full control for that user. With no entry for Everyone, the
/// Users group, `ALL APPLICATION PACKAGES` or any AppContainer SID, neither
/// another user nor a jailed worker can open the pipe; protection keeps a
/// parent's inheritable entries out.
#[must_use]
pub fn security_descriptor(owner_sid: &str) -> String {
    format!("O:{owner_sid}D:P(A;;GA;;;{owner_sid})")
}

/// The hub pipe a client found belongs to another user: someone created
/// the machine-wide name first, so the client must send it nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("hub pipe {name} is owned by another user ({owner}); not connecting")]
pub struct ForeignOwner {
    /// The full pipe name, `\\.\pipe\eawf-hub-...`.
    pub name: String,
    /// The SID that owns the pipe.
    pub owner: String,
}

/// Checks the owner a client read from the pipe `name` against its own
/// user, before its first request.
///
/// `owner_sid` is the pipe's owner as the system reports it and `own_sid`
/// the client's user SID, both in string form.
///
/// # Errors
///
/// Returns [`ForeignOwner`] when the two SIDs differ.
pub fn check_owner(name: &str, owner_sid: &str, own_sid: &str) -> Result<(), ForeignOwner> {
    if owner_sid == own_sid {
        Ok(())
    } else {
        Err(ForeignOwner {
            name: name.to_owned(),
            owner: owner_sid.to_owned(),
        })
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::iter;
    use std::os::windows::io::{AsRawHandle as _, BorrowedHandle};
    use std::ptr;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_SUCCESS};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID,
    };
    use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, WaitNamedPipeW};

    use crate::sid::{Local, process_user_sid, win32_error};

    /// The longest wait [`wait`] passes on: `u32::MAX` milliseconds means
    /// forever to `WaitNamedPipeW`.
    const LONGEST_WAIT_MS: u32 = u32::MAX - 1;

    /// Gives the pipe behind `pipe` the owner and DACL of
    /// [`super::security_descriptor`] for `owner_sid`.
    ///
    /// The descriptor belongs to the pipe, not to one instance, so the
    /// instances created after this call share it. The handle must have
    /// been created with `WRITE_DAC` and `WRITE_OWNER` access.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when `owner_sid` is not a SID,
    /// is not a valid owner for the calling token, or the handle lacks
    /// the access to change the descriptor.
    #[allow(unsafe_code)]
    pub fn protect(pipe: BorrowedHandle<'_>, owner_sid: &str) -> io::Result<()> {
        let text: Vec<u16> = super::security_descriptor(owner_sid)
            .encode_utf16()
            .chain(iter::once(0))
            .collect();
        let mut descriptor = Local(ptr::null_mut());
        // SAFETY: `text` is NUL-terminated; the call writes a LocalAlloc'd
        // self-relative descriptor into `descriptor`, which frees it.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor.0,
                ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut owner: PSID = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let (mut present, mut defaulted) = (0, 0);
        // SAFETY: `descriptor` is a valid descriptor; both calls write
        // pointers into it, which stay valid while `descriptor` lives.
        let read = unsafe {
            GetSecurityDescriptorOwner(descriptor.0, &raw mut owner, &raw mut defaulted) != 0
                && GetSecurityDescriptorDacl(
                    descriptor.0,
                    &raw mut present,
                    &raw mut dacl,
                    &raw mut defaulted,
                ) != 0
        };
        if !read {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` is a live handle, and `owner` and `dacl` point
        // into `descriptor`, which outlives the call.
        let status = unsafe {
            SetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                ptr::null_mut(),
                dacl,
                ptr::null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(win32_error(status));
        }
        Ok(())
    }

    /// Returns the user SID of the process at the client end of the
    /// connected server instance `pipe`.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the client's process id or
    /// its token cannot be read; a client of another user usually lands
    /// here, since its process is closed to this user.
    #[allow(unsafe_code)]
    pub fn client_user_sid(pipe: BorrowedHandle<'_>) -> io::Result<String> {
        let mut pid = 0_u32;
        // SAFETY: `pipe` is a live handle; the call writes one u32.
        if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &raw mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        process_user_sid(pid)
    }

    /// Tells whether `error` is `ERROR_PIPE_BUSY`: the pipe exists but no
    /// instance waits for a client right now.
    #[must_use]
    pub fn is_busy(error: &io::Error) -> bool {
        error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            == Some(ERROR_PIPE_BUSY)
    }

    /// Blocks until an instance of the pipe `name` waits for a client, or
    /// `timeout` passes.
    ///
    /// `timeout` is clamped to between 1 ms and about 49 days, because 0
    /// asks the system for the pipe's default wait.
    ///
    /// # Errors
    ///
    /// Returns the operating system error: a timeout, or `NotFound` when
    /// no pipe of that name exists.
    #[allow(unsafe_code)]
    pub fn wait(name: &str, timeout: Duration) -> io::Result<()> {
        let millis = u32::try_from(timeout.as_millis())
            .unwrap_or(LONGEST_WAIT_MS)
            .clamp(1, LONGEST_WAIT_MS);
        let name: Vec<u16> = name.encode_utf16().chain(iter::once(0)).collect();
        // SAFETY: `name` is NUL-terminated and outlives the call.
        if unsafe { WaitNamedPipeW(name.as_ptr(), millis) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
