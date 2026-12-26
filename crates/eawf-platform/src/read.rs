//! Reading a file in a folder a jailed process may write, where that
//! process may have put something else in the file's place.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::path::Path;

/// Reads the regular file `path` whole, at most `max` bytes of it. Its last
/// component is not followed when it is a link, and a FIFO, which would hold
/// a plain read up until something writes to it, is refused at once.
///
/// # Errors
///
/// Returns the system's error when the file is missing or cannot be read,
/// and [`io::ErrorKind::InvalidInput`] when it is not a regular file or
/// holds more than `max` bytes.
pub fn regular_file(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let refused = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {why}", path.display()),
        )
    };
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(refused("is not a regular file"));
    }
    // Something else may take its place in between, so the open neither
    // follows nor waits, and what it opened is looked at again.
    let file = open(path)?;
    if !file.metadata()?.is_file() {
        return Err(refused("is not a regular file"));
    }
    match at_most(file, max)? {
        Some(bytes) => Ok(bytes),
        None => Err(refused(&format!("holds more than {max} bytes"))),
    }
}

/// Returns what `file` holds; `None` when that is more than `max` bytes.
///
/// # Errors
///
/// Returns the system's error when the file cannot be read.
pub(crate) fn at_most(file: File, max: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max).then_some(bytes))
}

#[cfg(unix)]
fn open(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// Opens a link itself, whose metadata then shows no regular file.
#[cfg(windows)]
fn open(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;

    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}
