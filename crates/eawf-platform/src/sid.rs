//! Windows security identifiers in their string form, `S-1-5-21-...`: the
//! user of the current process, the user of another process and the owner
//! of a kernel object such as a named pipe.

#[cfg(windows)]
pub(crate) use imp::{Local, win32_error};
#[cfg(windows)]
pub use imp::{current_user_sid, object_owner_sid, process_user_sid};

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::{
        AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle,
    };
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// Memory a Win32 call allocated with `LocalAlloc`, freed on drop.
    pub(crate) struct Local(pub(crate) *mut c_void);

    impl Drop for Local {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from a call that allocates with
                // LocalAlloc and is freed exactly once, here.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// Returns the user SID of the current process's token.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the token cannot be opened
    /// or read.
    #[allow(unsafe_code)]
    pub fn current_user_sid() -> io::Result<String> {
        // SAFETY: GetCurrentProcess returns a pseudo handle that is valid
        // for the life of the process and needs no closing.
        let process = unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) };
        token_user_sid(process)
    }

    /// Returns the user SID of the token of process `pid`.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the process cannot be
    /// opened for a limited query, typically `PermissionDenied` for a
    /// process of another user, or its token cannot be read.
    #[allow(unsafe_code)]
    pub fn process_user_sid(pid: u32) -> io::Result<String> {
        // SAFETY: OpenProcess takes plain values and returns null on
        // failure.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh process handle that only this value
        // owns and closes.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        token_user_sid(process.as_handle())
    }

    /// Returns the owner SID of the kernel object behind `object`, such as
    /// a named pipe opened as a client.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the handle lacks read
    /// access to the object's security descriptor.
    #[allow(unsafe_code)]
    pub fn object_owner_sid(object: BorrowedHandle<'_>) -> io::Result<String> {
        let mut owner: PSID = ptr::null_mut();
        let mut descriptor = Local(ptr::null_mut());
        // SAFETY: `object` is a live handle; the call writes the owner and
        // a LocalAlloc'd descriptor into locals of this frame, and the
        // owner points into that descriptor, which outlives its use below.
        let status = unsafe {
            GetSecurityInfo(
                object.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &raw mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut descriptor.0,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(win32_error(status));
        }
        sid_string(owner)
    }

    /// Reads the user SID of the token of `process`.
    #[allow(unsafe_code)]
    fn token_user_sid(process: BorrowedHandle<'_>) -> io::Result<String> {
        let mut raw = ptr::null_mut();
        // SAFETY: `process` is a live handle; the call writes one token
        // handle into `raw`.
        if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &raw mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a fresh token handle that only this value owns.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut len = 0_u32;
        // SAFETY: a null buffer of length 0 asks only for the size, which
        // the call writes into `len`; its failure status is expected.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &raw mut len,
            )
        };
        // u64 cells keep the buffer aligned for the pointer TOKEN_USER holds.
        let mut buffer = vec![0_u64; len.div_ceil(8) as usize];
        // SAFETY: `buffer` holds at least `len` writable bytes.
        let read = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                len,
                &raw mut len,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call wrote a TOKEN_USER at the start of `buffer`,
        // which is aligned to 8 bytes and lives until the SID is converted.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        sid_string(user.User.Sid)
    }

    /// Converts a binary SID to its string form.
    #[allow(unsafe_code)]
    fn sid_string(sid: PSID) -> io::Result<String> {
        let mut text = ptr::null_mut();
        // SAFETY: `sid` points at a valid SID owned by the caller; the call
        // writes a LocalAlloc'd, NUL-terminated string into `text`.
        if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _free = Local(text.cast());
        let mut len = 0;
        // SAFETY: `text` is NUL-terminated, so every unit read up to and
        // including the NUL lies inside the allocation.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the `len` units before the NUL were just read.
        let units = unsafe { std::slice::from_raw_parts(text, len) };
        Ok(String::from_utf16_lossy(units))
    }

    /// Turns a status a Win32 call returned, rather than set as the last
    /// error, into an I/O error.
    pub(crate) fn win32_error(status: u32) -> io::Error {
        io::Error::from_raw_os_error(i32::try_from(status).unwrap_or(i32::MAX))
    }
}
