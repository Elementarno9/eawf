//! Page-cache eviction of a tree: on Linux every regular file under the
//! tree leaves the cache, as the kernel's own residency map shows, run as
//! the ordinary user; elsewhere eviction does nothing and counts 0.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_platform::evict::evict_tree;

type TestResult = Result<(), Box<dyn Error>>;

/// A folder below Cargo's per-target temporary folder, which lies on the
/// build disk; a `tmpfs` folder would keep its pages whatever the advice.
/// Removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> std::io::Result<Self> {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("evict-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Writes a file of `pages` pages of 4 KiB at `path`, so it has pages to
/// cache.
fn write_pages(path: &Path, pages: usize) -> std::io::Result<()> {
    fs::write(path, vec![0x5a_u8; pages * 4096])
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::os::fd::AsRawFd as _;
    use std::path::Path;

    /// Returns how many pages of the file at `path` are in the page cache,
    /// read through `mincore` on a shared read-only mapping of it.
    #[allow(unsafe_code)]
    pub fn resident_pages(path: &Path) -> std::io::Result<usize> {
        let file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(std::io::Error::other)?;
        // SAFETY: sysconf reads only its integer argument.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(std::io::Error::other)?;
        // SAFETY: a fresh shared read-only mapping of an open file of
        // `len` bytes, chosen by the kernel; nothing aliases it.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        let mut residency = vec![0_u8; len.div_ceil(page)];
        // SAFETY: `map` is the mapping of `len` bytes made above and
        // `residency` holds one byte per page of it.
        let status = unsafe { libc::mincore(map, len, residency.as_mut_ptr()) };
        let error = std::io::Error::last_os_error();
        // SAFETY: `map` and `len` are the mapping made above, unmapped
        // once and not touched afterwards.
        unsafe { libc::munmap(map, len) };
        if status != 0 {
            return Err(error);
        }
        Ok(residency.iter().filter(|byte| **byte & 1 == 1).count())
    }
}

#[cfg(target_os = "linux")]
#[test]
fn evict_tree_drops_every_file_of_the_tree_from_the_page_cache() -> TestResult {
    use linux::resident_pages;

    let scratch = Scratch::new("drop")?;
    let nested = scratch.0.join("a").join("b");
    fs::create_dir_all(&nested)?;
    let files = [scratch.0.join("top"), nested.join("deep")];
    for file in &files {
        write_pages(file, 64)?;
        // Read it back so its pages are cached even when the write
        // bypassed nothing.
        fs::read(file)?;
    }
    std::os::unix::fs::symlink(&files[0], scratch.0.join("link"))?;
    let before: Vec<usize> = files
        .iter()
        .map(|file| resident_pages(file))
        .collect::<Result<_, _>>()?;
    assert!(
        before.iter().all(|pages| *pages > 0),
        "cached before: {before:?}"
    );

    assert_eq!(evict_tree(&scratch.0)?, 2, "the link is not counted");

    let after: Vec<usize> = files
        .iter()
        .map(|file| resident_pages(file))
        .collect::<Result<_, _>>()?;
    assert_eq!(after, [0, 0], "cached after: {after:?}, before: {before:?}");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn evict_tree_of_an_empty_folder_evicts_nothing() -> TestResult {
    let scratch = Scratch::new("empty")?;
    assert_eq!(evict_tree(&scratch.0)?, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn evict_tree_of_a_missing_folder_is_not_found() {
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("evict-no-such-folder");
    let error = evict_tree(&missing).err();
    assert_eq!(
        error.map(|error| error.kind()),
        Some(std::io::ErrorKind::NotFound)
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn evict_tree_without_posix_fadvise_is_a_noop_returning_0() -> TestResult {
    let scratch = Scratch::new("noop")?;
    write_pages(&scratch.0.join("file"), 1)?;
    assert_eq!(evict_tree(&scratch.0)?, 0);
    Ok(())
}
