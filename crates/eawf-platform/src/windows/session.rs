//! Reading whether the hub's window station is interactive.

use std::io;
use std::mem;

use windows_sys::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
};

/// The `UOI_FLAGS` bit of a window station that has a visible display and
/// takes user input. `windows-sys` declares it under its window-messaging
/// feature, which nothing else here needs.
const WSF_VISIBLE: u32 = 0x0001;

/// Tells whether the window station of the current process is interactive,
/// that is whether its `UOI_FLAGS` carry `WSF_VISIBLE`. A service, an
/// OpenSSH session or a scheduled task without a desktop runs on a station
/// without it.
///
/// # Errors
///
/// Returns the operating system error when the process has no window
/// station or the station's flags cannot be read.
#[allow(unsafe_code)]
pub fn window_station_interactive() -> io::Result<bool> {
    // SAFETY: takes no argument; the handle it returns belongs to the
    // process and is never closed.
    let station = unsafe { GetProcessWindowStation() };
    if station.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut flags = USEROBJECTFLAGS::default();
    let mut needed = 0_u32;
    // SAFETY: `station` is the process's live station handle, and the
    // call writes at most the given size into `flags` and one u32 into
    // `needed`.
    let read = unsafe {
        GetUserObjectInformationW(
            station,
            UOI_FLAGS,
            (&raw mut flags).cast(),
            u32::try_from(mem::size_of::<USEROBJECTFLAGS>()).unwrap_or(0),
            &raw mut needed,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags.dwFlags & WSF_VISIBLE != 0)
}
