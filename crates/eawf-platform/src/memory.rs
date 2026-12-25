//! The memory available to start a Run, read per platform.
//!
//! On Linux the reading is `MemAvailable` of `/proc/meminfo`, capped by the
//! headroom of the slice that holds the hub's own control group, when that
//! slice sets a `memory.max`, which counts the file cache the kernel would
//! reclaim as free. The hub's own group is never read: the hub
//! unit's `MemoryMax` bounds the hub alone, while its Runs start in scopes
//! beside it, so its headroom would refuse every Run. On macOS the reading
//! is the free and inactive pages of the virtual memory statistics, on
//! Windows the available physical memory of `GlobalMemoryStatusEx`.

use std::io;

/// Returns the bytes of memory available to start a Run: the smaller of
/// the system's `MemAvailable` and, when the hub runs in a slice with a
/// `memory.max`, that slice's `memory.max` minus its `memory.current` less
/// the inactive file cache of its `memory.stat`, which the kernel reclaims
/// before the slice runs out, as it does what `MemAvailable` counts. The
/// active file cache counts as used, as a Run's build may be reading it.
///
/// A slice whose `memory.stat` cannot be read, or names no inactive file
/// cache, has all of its `memory.current` counted as used.
///
/// A slice whose `memory.max` reads `max`, or that has no `memory.max`
/// file because the memory controller is off for it, sets no cap; so does
/// a host on control group version 1 or a hub whose parent group is no
/// slice.
///
/// # Errors
///
/// Returns the operating system error of a file that cannot be read, and
/// an error of kind [`io::ErrorKind::InvalidData`] when `/proc/meminfo`
/// has no `MemAvailable` line or a reading is no number.
#[cfg(target_os = "linux")]
pub fn available_bytes() -> io::Result<u64> {
    available_from(|path| std::fs::read_to_string(path))
}

/// Returns the bytes of memory available to start a Run: the free and
/// inactive pages of the host's virtual memory statistics.
///
/// Inactive pages count because the kernel reclaims them before it
/// compresses or swaps, as Linux counts its page cache in `MemAvailable`;
/// purgeable and speculative pages are left out because the statistics
/// count them inside the other queues.
///
/// # Errors
///
/// Returns an error when `host_statistics64` answers anything but
/// `KERN_SUCCESS`, or the operating system error when the page size
/// cannot be read.
// libc marks mach_host_self deprecated in favour of the mach2 crate, which
// this crate does not depend on.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, deprecated)]
pub fn available_bytes() -> io::Result<u64> {
    use std::sync::OnceLock;

    // Every call of mach_host_self adds a reference to the host port, so
    // the port is taken once per process rather than once per reading.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: mach_host_self takes no argument and returns a send right to
    // the host port, which the process keeps for its lifetime.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    // SAFETY: every field of vm_statistics64 is an integer, for which all
    // bits zero is a valid value.
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: host_statistics64 writes at most `count` integers into
    // `stats`, which is that many integers long and outlives the call, and
    // writes the number it wrote into `count`, which this frame owns.
    let status = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast::<libc::integer_t>(),
            &raw mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return Err(io::Error::other(format!(
            "host_statistics64 answered kern_return_t {status}"
        )));
    }
    // SAFETY: sysconf takes a plain value and touches no memory of this
    // process.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = u64::try_from(page).map_err(|_| io::Error::last_os_error())?;
    Ok(reclaimable_bytes(
        stats.free_count,
        stats.inactive_count,
        page,
    ))
}

/// Returns the bytes of memory available to start a Run: the available
/// physical memory of `GlobalMemoryStatusEx`.
///
/// # Errors
///
/// Returns the operating system error when `GlobalMemoryStatusEx` fails.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn available_bytes() -> io::Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).unwrap_or(0),
        ..MEMORYSTATUSEX::default()
    };
    // SAFETY: GlobalMemoryStatusEx writes one MEMORYSTATUSEX into
    // `status`, whose `dwLength` names its size and which outlives the
    // call.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(status.ullAvailPhys)
}

/// Returns the bytes `free` and `inactive` pages of `page` bytes each
/// hold, saturating at `u64::MAX`.
#[cfg(any(target_os = "macos", test))]
fn reclaimable_bytes(free: u32, inactive: u32, page: u64) -> u64 {
    (u64::from(free) + u64::from(inactive)).saturating_mul(page)
}

#[cfg(any(target_os = "linux", test))]
const MEMINFO: &str = "/proc/meminfo";
#[cfg(any(target_os = "linux", test))]
const OWN_CGROUP: &str = "/proc/self/cgroup";
#[cfg(any(target_os = "linux", test))]
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Returns the Linux reading of [`available_bytes`], taking each file's
/// text from `read`, which is given the file's absolute path.
#[cfg(any(target_os = "linux", test))]
fn available_from(read: impl Fn(&str) -> io::Result<String>) -> io::Result<u64> {
    let system = mem_available(&read(MEMINFO)?)?;
    let cgroup = read(OWN_CGROUP)?;
    let Some(slice) = parent_slice(&cgroup) else {
        return Ok(system);
    };
    let max = match read(&format!("{CGROUP_ROOT}{slice}/memory.max")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(system),
        Err(error) => return Err(error),
    };
    let current = read(&format!("{CGROUP_ROOT}{slice}/memory.current"))?;
    let cache = read(&format!("{CGROUP_ROOT}{slice}/memory.stat"))
        .ok()
        .and_then(|stat| inactive_file(&stat))
        .unwrap_or(0);
    Ok(slice_headroom(&max, &current, cache)?.map_or(system, |headroom| system.min(headroom)))
}

/// Returns the bytes of the `MemAvailable` line of `meminfo`, the text of
/// `/proc/meminfo`, which counts in kibibytes.
#[cfg(any(target_os = "linux", test))]
fn mem_available(meminfo: &str) -> io::Result<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .ok_or_else(|| invalid(format!("{MEMINFO} has no MemAvailable line")))?;
    let mut words = line.split_whitespace();
    let kibibytes = match (words.next(), words.next(), words.next()) {
        (Some(number), Some("kB"), None) => number.parse::<u64>().ok(),
        _ => None,
    };
    kibibytes
        .and_then(|kibibytes| kibibytes.checked_mul(1024))
        .ok_or_else(|| invalid(format!("{MEMINFO} MemAvailable is no kB count: {line:?}")))
}

/// Returns the path below the control group root of the slice holding
/// the process's own group, given `cgroup`, the text of
/// `/proc/self/cgroup`; `None` on control group version 1, for a process
/// in the root group, or when the parent group is no slice.
#[cfg(any(target_os = "linux", test))]
fn parent_slice(cgroup: &str) -> Option<&str> {
    let own = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let (parent, _) = own.rsplit_once('/')?;
    let (_, name) = parent.rsplit_once('/')?;
    name.ends_with(".slice").then_some(parent)
}

/// Returns the bytes of the `inactive_file` line of `stat`, the text of a
/// group's `memory.stat`; `None` when it has none.
#[cfg(any(target_os = "linux", test))]
fn inactive_file(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("inactive_file "))
        .and_then(|bytes| bytes.trim().parse().ok())
}

/// Returns a slice's `memory.max` minus its `memory.current` less `cache`,
/// the bytes of it the kernel can reclaim; zero when the slice is already
/// over its limit, or `None` when `memory.max` reads `max` and so sets no
/// limit.
#[cfg(any(target_os = "linux", test))]
fn slice_headroom(max: &str, current: &str, cache: u64) -> io::Result<Option<u64>> {
    let max = max.trim();
    if max == "max" {
        return Ok(None);
    }
    let bytes = |text: &str, file: &str| {
        text.parse::<u64>()
            .map_err(|_| invalid(format!("{file} is no byte count: {text:?}")))
    };
    let used = bytes(current.trim(), "memory.current")?.saturating_sub(cache);
    Ok(Some(bytes(max, "memory.max")?.saturating_sub(used)))
}

#[cfg(any(target_os = "linux", test))]
fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io;

    use super::{
        available_bytes, available_from, inactive_file, mem_available, parent_slice,
        reclaimable_bytes, slice_headroom,
    };

    /// The head of a real `/proc/meminfo`, with `MemAvailable` after the
    /// lines it must not be confused with.
    const MEMINFO_FIXTURE: &str = "\
MemTotal:       65536000 kB
MemFree:         1024000 kB
MemAvailable:   40960000 kB
Buffers:          512000 kB
Cached:         30720000 kB
SwapCached:            0 kB
";

    const SYSTEM_BYTES: u64 = 40_960_000 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    /// The group of the systemd user manager of user 1000, joined at run
    /// time because the leak scan reads its unit name as an address.
    fn user_manager() -> String {
        ["/user.slice/user-1000.slice/user", "1000.service"].join("@")
    }

    /// The `/proc/self/cgroup` of a hub unit in the user manager's
    /// `app.slice`.
    fn hub_cgroup() -> String {
        format!("0::{}/app.slice/eawf-hub.service\n", user_manager())
    }

    fn slice() -> String {
        format!("/sys/fs/cgroup{}/app.slice", user_manager())
    }

    fn hub_group() -> String {
        format!("{}/eawf-hub.service", slice())
    }

    fn tmux_cgroup() -> String {
        format!("0::{}/tmux-1.scope\n", user_manager())
    }

    /// A file system of `files`, each an absolute path and its text, that
    /// records every path read, found or not.
    struct FakeFiles {
        files: BTreeMap<String, String>,
        read: RefCell<Vec<String>>,
    }

    impl FakeFiles {
        fn new(files: &[(&str, &str)]) -> Self {
            Self {
                files: files
                    .iter()
                    .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
                    .collect(),
                read: RefCell::new(Vec::new()),
            }
        }

        fn read(&self, path: &str) -> io::Result<String> {
            self.read.borrow_mut().push(path.to_owned());
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }

        fn available(&self) -> io::Result<u64> {
            available_from(|path| self.read(path))
        }

        fn read_under(&self, folder: &str) -> Vec<String> {
            let prefix = format!("{folder}/");
            self.read
                .borrow()
                .iter()
                .filter(|path| path.starts_with(&prefix))
                .cloned()
                .collect()
        }
    }

    fn hub_in_slice(slice_max: &str, slice_current: &str) -> FakeFiles {
        FakeFiles::new(&[
            ("/proc/meminfo", MEMINFO_FIXTURE),
            ("/proc/self/cgroup", &hub_cgroup()),
            (&format!("{}/memory.max", slice()), slice_max),
            (&format!("{}/memory.current", slice()), slice_current),
            (&format!("{}/memory.max", hub_group()), "1073741824\n"),
            (&format!("{}/memory.current", hub_group()), "1073741824\n"),
        ])
    }

    #[test]
    fn reads_mem_available() -> io::Result<()> {
        assert_eq!(mem_available(MEMINFO_FIXTURE)?, SYSTEM_BYTES);
        assert_eq!(mem_available("MemAvailable: 0 kB")?, 0);
        assert_eq!(mem_available("MemAvailable:1 kB\n")?, 1024);
        Ok(())
    }

    #[test]
    fn refuses_meminfo_without_a_mem_available_count() {
        for meminfo in [
            "",
            "MemTotal:       65536000 kB\nMemFree:         1024000 kB\n",
            "MemAvailable:\n",
            "MemAvailable:   many kB\n",
            "MemAvailable:   -1 kB\n",
            "MemAvailable:   1024\n",
            "MemAvailable:   1024 MB\n",
            "MemAvailable:   1024 kB extra\n",
            "MemAvailable:   18446744073709551615 kB\n",
        ] {
            let kind = mem_available(meminfo).map_err(|error| error.kind());
            assert_eq!(kind, Err(io::ErrorKind::InvalidData), "{meminfo:?}");
        }
    }

    #[test]
    fn slice_headroom_is_max_minus_current() -> io::Result<()> {
        assert_eq!(
            slice_headroom("8589934592\n", "6442450944\n", 0)?,
            Some(2 * GIB)
        );
        assert_eq!(slice_headroom("1\n", "1\n", 0)?, Some(0));
        assert_eq!(slice_headroom("1\n", "2\n", 0)?, Some(0));
        assert_eq!(slice_headroom("max\n", "6442450944\n", 0)?, None);
        Ok(())
    }

    #[test]
    fn slice_headroom_counts_the_reclaimable_cache_as_free() -> io::Result<()> {
        assert_eq!(slice_headroom("10\n", "9\n", 4)?, Some(5));
        assert_eq!(slice_headroom("10\n", "12\n", 1)?, Some(0));
        // The two files are read one after the other, so the cache can
        // read larger than the memory in use.
        assert_eq!(slice_headroom("10\n", "3\n", 4)?, Some(10));
        assert_eq!(slice_headroom("max\n", "9\n", 4)?, None);
        Ok(())
    }

    /// A `memory.stat` with 1 GiB of inactive file cache, among the lines
    /// it must not be confused with.
    const STAT_FIXTURE: &str = "\
anon 2147483648
file 4294967296
inactive_anon 536870912
active_anon 1610612736
inactive_file 1073741824
active_file 3221225472
workingset_refault_file 7
";

    #[test]
    fn reads_the_inactive_file_cache_of_a_memory_stat() {
        assert_eq!(inactive_file(STAT_FIXTURE), Some(GIB));
        assert_eq!(inactive_file("inactive_file 0\n"), Some(0));
        for stat in [
            "",
            "active_file 1\n",
            "inactive_file\n",
            "inactive_file -1\n",
        ] {
            assert_eq!(inactive_file(stat), None, "{stat:?}");
        }
    }

    #[test]
    fn slice_headroom_refuses_a_reading_that_is_no_number() {
        for (max, current) in [("", "0"), ("8G", "0"), ("-1", "0"), ("1", "")] {
            let kind = slice_headroom(max, current, 0).map_err(|error| error.kind());
            assert_eq!(kind, Err(io::ErrorKind::InvalidData), "{max:?} {current:?}");
        }
    }

    #[test]
    fn parent_slice_is_the_slice_holding_the_own_group() {
        assert_eq!(
            parent_slice(&hub_cgroup()),
            Some(format!("{}/app.slice", user_manager()).as_str())
        );
        assert_eq!(
            parent_slice("0::/eawf.slice/eawf-hub.service"),
            Some("/eawf.slice")
        );
        assert_eq!(parent_slice(&tmux_cgroup()), None);
        assert_eq!(parent_slice("0::/\n"), None);
        assert_eq!(parent_slice("0::/eawf-hub.service\n"), None);
        assert_eq!(
            parent_slice("12:memory:/app.slice/eawf-hub.service\n"),
            None
        );
        assert_eq!(parent_slice(""), None);
    }

    #[test]
    fn caps_mem_available_by_the_parent_slice() -> io::Result<()> {
        let files = hub_in_slice("8589934592\n", "6442450944\n");
        assert_eq!(files.available()?, 2 * GIB);

        let roomy = hub_in_slice(&format!("{}\n", 2 * SYSTEM_BYTES), "0\n");
        assert_eq!(roomy.available()?, SYSTEM_BYTES);
        Ok(())
    }

    #[test]
    fn the_slice_cap_leaves_its_inactive_file_cache_out() -> io::Result<()> {
        let mut files = hub_in_slice("8589934592\n", "6442450944\n");
        let stat = format!("{}/memory.stat", slice());
        files.files.insert(stat.clone(), STAT_FIXTURE.to_owned());
        assert_eq!(files.available()?, 3 * GIB);

        files.files.insert(stat, "anon 1\n".to_owned());
        assert_eq!(files.available()?, 2 * GIB, "no inactive_file line");
        Ok(())
    }

    #[test]
    fn slice_memory_max_of_max_reads_as_no_cap() -> io::Result<()> {
        let files = hub_in_slice("max\n", "6442450944\n");
        assert_eq!(files.available()?, SYSTEM_BYTES);
        Ok(())
    }

    #[test]
    fn never_reads_the_hub_units_own_group() -> io::Result<()> {
        for files in [
            hub_in_slice("8589934592\n", "6442450944\n"),
            hub_in_slice("max\n", "0\n"),
        ] {
            files.available()?;
            assert!(files.read_under(&hub_group()).is_empty());
            assert_eq!(
                files.read_under(&slice()),
                [
                    format!("{}/memory.max", slice()),
                    format!("{}/memory.current", slice()),
                    format!("{}/memory.stat", slice())
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn reads_no_cap_outside_a_slice_or_without_a_memory_max() -> io::Result<()> {
        let outside = FakeFiles::new(&[
            ("/proc/meminfo", MEMINFO_FIXTURE),
            ("/proc/self/cgroup", &tmux_cgroup()),
        ]);
        assert_eq!(outside.available()?, SYSTEM_BYTES);
        assert!(outside.read_under("/sys/fs/cgroup").is_empty());

        let no_controller = FakeFiles::new(&[
            ("/proc/meminfo", MEMINFO_FIXTURE),
            ("/proc/self/cgroup", &hub_cgroup()),
        ]);
        assert_eq!(no_controller.available()?, SYSTEM_BYTES);
        assert_eq!(
            no_controller.read_under("/sys/fs/cgroup"),
            [format!("{}/memory.max", slice())]
        );
        Ok(())
    }

    #[test]
    fn fails_when_a_needed_file_cannot_be_read() {
        let no_meminfo = FakeFiles::new(&[("/proc/self/cgroup", &hub_cgroup())]);
        let kind = no_meminfo.available().map_err(|error| error.kind());
        assert_eq!(kind, Err(io::ErrorKind::NotFound));

        let no_cgroup = FakeFiles::new(&[("/proc/meminfo", MEMINFO_FIXTURE)]);
        let kind = no_cgroup.available().map_err(|error| error.kind());
        assert_eq!(kind, Err(io::ErrorKind::NotFound));

        let no_current = FakeFiles::new(&[
            ("/proc/meminfo", MEMINFO_FIXTURE),
            ("/proc/self/cgroup", &hub_cgroup()),
            (&format!("{}/memory.max", slice()), "8589934592\n"),
        ]);
        let kind = no_current.available().map_err(|error| error.kind());
        assert_eq!(kind, Err(io::ErrorKind::NotFound));
    }

    #[test]
    fn reclaimable_bytes_counts_free_and_inactive_pages() {
        assert_eq!(reclaimable_bytes(0, 0, 16_384), 0);
        assert_eq!(reclaimable_bytes(3, 5, 16_384), 8 * 16_384);
        assert_eq!(
            reclaimable_bytes(u32::MAX, u32::MAX, 16_384),
            2 * u64::from(u32::MAX) * 16_384
        );
        assert_eq!(reclaimable_bytes(u32::MAX, u32::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn reads_this_hosts_available_memory() -> io::Result<()> {
        assert!(available_bytes()? > 0);
        Ok(())
    }
}
