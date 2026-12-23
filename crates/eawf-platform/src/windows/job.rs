//! The job object that holds a container's memory and process limits.

use std::io;
use std::mem;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::ptr;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

/// Puts process `pid` in a new unnamed job object whose processes together
/// commit at most `memory_max_bytes` and of which at most
/// `active_processes` run at once.
///
/// The hub's handle to the job closes on return; the job and its limits
/// stay while a process in it runs. A process the target started before
/// this call stays outside the job, so the caller applies it right after
/// the start.
///
/// # Errors
///
/// Returns the operating system error when the job cannot be created or
/// limited, when process `pid` cannot be opened with the quota and
/// terminate rights an assignment needs, or when the system refuses the
/// assignment, such as for a process in a job that allows no nested job.
#[allow(unsafe_code)]
pub fn limit(pid: u32, memory_max_bytes: u64, active_processes: u32) -> io::Result<()> {
    // SAFETY: null attributes and a null name ask for an unnamed job with
    // the default descriptor; the call returns null on failure.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh job handle that only this value owns and
    // closes.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            ActiveProcessLimit: active_processes,
            ..JOBOBJECT_BASIC_LIMIT_INFORMATION::default()
        },
        JobMemoryLimit: usize::try_from(memory_max_bytes).unwrap_or(usize::MAX),
        ..JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default()
    };
    // SAFETY: `job` is live, and `limits` is the structure the class names,
    // read for exactly its size.
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            u32::try_from(mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess takes plain values and returns null on failure.
    let raw = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh process handle that only this value owns
    // and closes.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: both handles are live for the call.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
