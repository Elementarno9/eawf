//! Appending to a file in a folder a jailed process may write, where that
//! process may have put a link in the file's place.

use std::fs::File;
use std::io;
use std::path::Path;

/// Opens the file `path` for appending, creating it when it does not
/// exist, on Unix for its owner alone. No link is followed, neither at the
/// file nor at the folder that holds it, and no file is created through
/// one: a symbolic link, a Windows junction and any other reparse point is
/// refused. The folders above that one are the caller's to trust.
///
/// Returns the open file, which is a regular file with one link.
///
/// # Errors
///
/// Returns the system's error when the folder is missing or a link, or the
/// file cannot be opened, and [`io::ErrorKind::InvalidInput`] when `path`
/// names no file in a folder, or names a file that is not a regular one or
/// that has another link, whose other name may lie anywhere.
pub fn append_only_file(path: &Path) -> io::Result<File> {
    let refused = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {why}", path.display()),
        )
    };
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(refused("names no file in a folder"));
    };
    let file = imp::open(folder, name)?;
    if file.metadata()?.is_file() && imp::links(&file)? == 1 {
        return Ok(file);
    }
    Err(refused("is not a regular file with one link"))
}

#[cfg(unix)]
mod imp {
    use std::ffi::{CString, OsStr};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    /// The mode of a file made here.
    const OWNER_ONLY: libc::c_uint = 0o600;

    /// Opens `name` below the open `folder`, so the folder cannot be
    /// swapped in between. `O_NONBLOCK` keeps a FIFO nobody reads from
    /// holding the caller up; it means nothing for a regular file.
    #[allow(unsafe_code)]
    pub(super) fn open(folder: &Path, name: &OsStr) -> io::Result<File> {
        let folder = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(folder)?;
        let name = CString::new(name.as_bytes())?;
        let flags = libc::O_WRONLY
            | libc::O_APPEND
            | libc::O_CREAT
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | libc::O_CLOEXEC;
        // SAFETY: `folder` is an open descriptor and `name` a string with a
        // NUL end; both outlive the call, which keeps neither.
        let opened = unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), flags, OWNER_ONLY) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned this descriptor just now, so nothing
        // else owns it.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(opened) }))
    }

    /// Returns how many names `file` has.
    pub(super) fn links(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.nlink())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetFileInformationByHandle,
    };

    /// Opens `name` in `folder` while a handle that shares no delete holds
    /// the folder, so it cannot be renamed and swapped in between.
    pub(super) fn open(folder: &Path, name: &OsStr) -> io::Result<File> {
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(folder)?;
        plain(&held, folder)?;
        let path = folder.join(name);
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        plain(&file, &path)?;
        Ok(file)
    }

    /// Refuses `opened`, found at `path`, when it is a reparse point: a
    /// symbolic link, a junction or another redirection.
    fn plain(opened: &File, path: &Path) -> io::Result<()> {
        if opened.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a link", path.display()),
        ))
    }

    /// Returns how many names `file` has.
    #[allow(unsafe_code)]
    pub(super) fn links(file: &File) -> io::Result<u64> {
        // SAFETY: the structure holds integers only, for which zero bytes
        // are a value.
        let mut found: BY_HANDLE_FILE_INFORMATION = unsafe { mem::zeroed() };
        // SAFETY: the handle is open for the call, which writes one
        // structure into `found`, owned by this frame.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut found) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(u64::from(found.nNumberOfLinks))
    }
}
