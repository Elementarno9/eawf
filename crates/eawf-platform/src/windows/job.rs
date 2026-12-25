//! Job objects: one that holds a container's memory and process limits, and
//! one that ends a process with those it started.

use std::io;
use std::mem;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::process::Child;
use std::ptr;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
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
    let job = create()?;
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            ActiveProcessLimit: active_processes,
            ..JOBOBJECT_BASIC_LIMIT_INFORMATION::default()
        },
        JobMemoryLimit: usize::try_from(memory_max_bytes).unwrap_or(usize::MAX),
        ..JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default()
    };
    set(&job, &limits)?;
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

/// Gives `job` the limits `limits`.
///
/// # Errors
///
/// Returns the operating system error.
#[allow(unsafe_code)]
fn set(job: &OwnedHandle, limits: &JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> io::Result<()> {
    // SAFETY: `job` is live, and `limits` is the structure the class names,
    // read for exactly its size.
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(limits).cast(),
            u32::try_from(mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Creates an unnamed job object with no limit.
///
/// # Errors
///
/// Returns the operating system error.
#[allow(unsafe_code)]
fn create() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and a null name ask for an unnamed job with
    // the default descriptor; the call returns null on failure.
    let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh job handle that only this value owns and
    // closes.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// An unnamed job object whose processes end together, at the latest when
/// it is dropped or the process that holds it ends, however it does.
#[derive(Debug)]
pub struct Job(OwnedHandle);

impl Job {
    /// Creates the job with no process in it.
    ///
    /// # Errors
    ///
    /// Returns the operating system error.
    pub fn new() -> io::Result<Self> {
        let job = create()?;
        set(
            &job,
            &JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..JOBOBJECT_BASIC_LIMIT_INFORMATION::default()
                },
                ..JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default()
            },
        )?;
        Ok(Self(job))
    }

    /// Puts `child` in the job, and with it each process it starts from
    /// now on.
    ///
    /// # Errors
    ///
    /// Returns the operating system error, as for a child that is in a job
    /// that allows no nested job.
    #[allow(unsafe_code)]
    pub fn assign(&self, child: &Child) -> io::Result<()> {
        // SAFETY: both handles are live for the call, and the handle of a
        // child holds every right on it.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process in the job.
    ///
    /// # Errors
    ///
    /// Returns the operating system error.
    #[allow(unsafe_code)]
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: the job handle is live for the call.
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Returns how many processes in the job have not ended.
    ///
    /// # Errors
    ///
    /// Returns the operating system error.
    #[allow(unsafe_code)]
    pub fn active_processes(&self) -> io::Result<u32> {
        let mut counts = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the job handle is live, and `counts` is the structure the
        // class names, written for at most its size.
        let read = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut counts).cast(),
                u32::try_from(mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>())
                    .unwrap_or(0),
                ptr::null_mut(),
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(counts.ActiveProcesses)
    }
}
