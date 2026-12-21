//! The file-watch instance: entry events of watched directories, the end
//! of a watch, and the refusals of paths it cannot watch.

use std::io;

use eawf_platform::watch::Watcher;

#[cfg(not(target_os = "linux"))]
#[test]
fn watch_is_unsupported_without_inotify() {
    let error = Watcher::new().err().map(|error| error.kind());
    assert_eq!(error, Some(io::ErrorKind::Unsupported));
}

#[cfg(target_os = "linux")]
mod linux {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::os::fd::AsRawFd as _;
    use std::time::{Duration, Instant};

    use eawf_platform::watch::{Event, WatchId};

    use super::{Watcher, io};

    type TestResult = Result<(), Box<dyn Error>>;

    /// A folder under the system temporary folder, removed on drop; this
    /// crate has no temporary-folder dependency.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> io::Result<Self> {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "eawf-watch-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Best effort: a leftover folder in the temporary folder is
            // harmless and must not fail the test that made it.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// How long a test waits for an event the kernel queues at once.
    const EVENT_WAIT: Duration = Duration::from_secs(5);

    /// Reads events until `wanted` is among them or [`EVENT_WAIT`] passes,
    /// returning every event read.
    fn read_until(watcher: &Watcher, wanted: &Event) -> io::Result<Vec<Event>> {
        let deadline = Instant::now() + EVENT_WAIT;
        let mut seen = Vec::new();
        while !seen.contains(wanted) {
            match watcher.read_events() {
                Ok(events) => seen.extend(events),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("no {wanted:?} within {EVENT_WAIT:?}; saw {seen:?}"),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(seen)
    }

    fn entry(watch: WatchId, name: &str) -> Event {
        Event::Entry {
            watch,
            name: OsString::from(name),
        }
    }

    #[test]
    fn watch_reports_entries_created_renamed_and_deleted() -> TestResult {
        let dir = TempDir::new()?;
        let watcher = Watcher::new()?;
        let id = watcher.add_dir(dir.path())?;
        assert_eq!(watcher.add_dir(dir.path())?, id, "one id per directory");

        fs::write(dir.path().join("HEAD.lock"), "ref: refs/heads/main\n")?;
        read_until(&watcher, &entry(id, "HEAD.lock"))?;
        fs::rename(dir.path().join("HEAD.lock"), dir.path().join("HEAD"))?;
        read_until(&watcher, &entry(id, "HEAD"))?;
        fs::remove_file(dir.path().join("HEAD"))?;
        read_until(&watcher, &entry(id, "HEAD"))?;
        Ok(())
    }

    #[test]
    fn watch_reads_would_block_when_nothing_is_queued() -> TestResult {
        let watcher = Watcher::new()?;
        let error = watcher.read_events().err().map(|error| error.kind());
        assert_eq!(error, Some(io::ErrorKind::WouldBlock));
        Ok(())
    }

    #[test]
    fn watch_reports_gone_when_the_directory_is_deleted_or_removed() -> TestResult {
        let parent = TempDir::new()?;
        let deleted = parent.path().join("refs");
        let removed = parent.path().join("worktrees");
        fs::create_dir(&deleted)?;
        fs::create_dir(&removed)?;
        let watcher = Watcher::new()?;
        let deleted_id = watcher.add_dir(&deleted)?;
        let removed_id = watcher.add_dir(&removed)?;

        fs::remove_dir(&deleted)?;
        read_until(&watcher, &Event::Gone(deleted_id))?;
        watcher.remove(removed_id)?;
        read_until(&watcher, &Event::Gone(removed_id))?;
        let again = watcher.remove(removed_id).err().map(|error| error.kind());
        assert_eq!(again, Some(io::ErrorKind::InvalidInput));
        Ok(())
    }

    #[test]
    fn watch_refuses_a_missing_path_a_file_and_a_nul_byte() -> TestResult {
        let dir = TempDir::new()?;
        let file = dir.path().join("packed-refs");
        fs::write(&file, "")?;
        let watcher = Watcher::new()?;
        let kind = |path: &std::path::Path| watcher.add_dir(path).err().map(|error| error.kind());
        assert_eq!(
            kind(&dir.path().join("absent")),
            Some(io::ErrorKind::NotFound)
        );
        assert_eq!(kind(&file), Some(io::ErrorKind::NotADirectory));
        assert_eq!(
            kind(std::path::Path::new("refs\0heads")),
            Some(io::ErrorKind::InvalidInput)
        );
        Ok(())
    }

    #[test]
    fn watch_is_one_inotify_descriptor_for_many_directories() -> TestResult {
        let dir = TempDir::new()?;
        let watcher = Watcher::new()?;
        for name in ["refs", "heads", "tags"] {
            fs::create_dir(dir.path().join(name))?;
            watcher.add_dir(&dir.path().join(name))?;
        }
        let fd = watcher.as_raw_fd();
        let link = fs::read_link(format!("/proc/self/fd/{fd}"))?;
        assert_eq!(link.as_os_str(), "anon_inode:inotify");
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
        let watches = info
            .lines()
            .filter(|line| line.starts_with("inotify wd:"))
            .count();
        assert_eq!(watches, 3);
        Ok(())
    }
}
