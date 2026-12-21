//! Eviction of a file from the page cache, so a probe reads cold.
//!
//! On Linux each regular file is synced and then dropped from the page
//! cache with `posix_fadvise(POSIX_FADV_DONTNEED)`, which any process that
//! can open the file may call: no root is needed. The sync comes first
//! because the kernel keeps dirty pages in the cache whatever the advice.
//! Other hosts have no such call, so eviction there does nothing.

use std::io;
use std::path::Path;

/// Drops the page cache of every regular file under `root`, the folder
/// itself and every folder below it, and returns how many files it
/// evicted.
///
/// A symbolic link below `root` is neither followed nor counted; `root`
/// itself may be one. On a host without `posix_fadvise` (every host but
/// Linux) nothing is read and the count is 0.
///
/// # Errors
///
/// Returns the operating system error of the first folder that cannot be
/// listed, or file that cannot be opened, synced or advised.
#[cfg(target_os = "linux")]
pub fn evict_tree(root: &Path) -> io::Result<usize> {
    let mut evicted = 0;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                evict_file(&entry.path())?;
                evicted += 1;
            }
        }
    }
    Ok(evicted)
}

/// Drops the page cache of every regular file under `root`; this host has
/// no `posix_fadvise`, so it does nothing and evicts no file.
///
/// # Errors
///
/// Never fails on this host.
#[cfg(not(target_os = "linux"))]
pub fn evict_tree(root: &Path) -> io::Result<usize> {
    let _ = root;
    Ok(0)
}

/// Syncs the file at `path` and advises the kernel to drop all its cached
/// pages.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn evict_file(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;

    let file = std::fs::File::open(path)?;
    file.sync_data()?;
    // SAFETY: posix_fadvise reads only its integer arguments; `file` keeps
    // the descriptor open for the whole call.
    let status = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    // posix_fadvise returns the error number instead of setting errno.
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    Ok(())
}
