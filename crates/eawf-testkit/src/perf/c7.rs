//! Check 7, threads and watches: the hub's Tokio worker threads at rest,
//! its blocking threads at the peak of a read and write load over every
//! registered repository, and its inotify instances meanwhile.
//!
//! The runtime names every worker and blocking thread `eawfd`, as the
//! kernel also names the main thread after the binary; the main thread
//! is the one whose thread id is the process id, and is not counted.
//! Worker threads start with the runtime, so the runtime threads of a
//! hub that has served nothing but pings are its workers; any runtime
//! thread above them later is a blocking thread. A thread counts only
//! once it has kept the runtime name across two samples (see
//! `settled_runtime_threads`).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{Daemon, Opened, Repos, Row, Shadow, append, fixtures, read, served};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 7;

/// The pinned threshold.
pub const THRESHOLD: &str =
    "at most 2 Tokio workers plus 16 blocking threads and exactly 1 inotify instance";

/// The registered repositories a probe binary loads.
pub const REPOS: usize = 10;

/// How long a probe binary keeps the load on.
pub const WINDOW: Duration = Duration::from_secs(4);

/// The connections that load the hub at once; more than the blocking
/// threads allowed, so the pool reaches its cap if the cap is missing.
const LOADERS: usize = 32;

/// The most worker threads allowed.
const WORKERS_LIMIT: usize = 2;

/// The most blocking threads allowed.
const BLOCKING_LIMIT: usize = 16;

/// The name the runtime gives its threads.
const RUNTIME_THREAD: &str = "eawfd";

/// The link target of a descriptor that is an inotify instance.
const INOTIFY_LINK: &str = "anon_inode:inotify";

/// The pause between two samples of the hub's threads and descriptors;
/// long enough for a new thread to have named itself by the next one.
const SAMPLE: Duration = Duration::from_millis(5);

/// The threads and watches of one loaded hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Threads {
    /// The runtime threads of the ready hub before any repository
    /// request: its workers.
    pub workers: usize,
    /// The most runtime threads above the workers at any sample.
    pub blocking_peak: usize,
    /// The most inotify instances at any sample.
    pub inotify_peak: usize,
    /// The inotify instances at the last sample, after the load.
    pub inotify_last: usize,
    /// The shadow import among the loaded repositories.
    pub shadow: Option<Opened>,
}

/// Serves `repos` repositories through a first hub, `shadow` among them
/// when given and the rest registered fresh, shuts it down, starts a
/// second hub and counts its workers once ready, opens the shadow import,
/// then loads the hub from many connections with reads and appends over
/// every repository for `window`, sampling its threads and inotify
/// instances. The shadow import refuses the appends, as it is read-only.
///
/// # Errors
///
/// Returns the error of a fixture step, a hub that exits or misses its
/// start wait, a shadow read the hub refuses, a load request that fails
/// on its connection, and a `/proc` folder of the hub that cannot be
/// listed.
pub fn measure(repos: usize, window: Duration, shadow: Option<&Shadow>) -> io::Result<Threads> {
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let mut setup = Daemon::start(&home)?;
    let mut client = setup.ready()?;
    let served_repos = Repos::create(&mut client, &home, parent.path(), repos, shadow)?;
    setup.shutdown(&mut client)?;
    let roots = Arc::new(served_repos.all());

    let mut hub = Daemon::start(&home)?;
    let mut client = hub.ready()?;
    let pid = hub.pid();
    let mut earlier = thread_names(pid)?;
    thread::sleep(SAMPLE);
    let mut now = thread_names(pid)?;
    let workers = settled_runtime_threads(&earlier, &now);
    let (mut runtime_peak, mut inotify_peak) = (workers, inotify_instances(pid)?);
    let opened = served_repos.open_shadow(&mut client)?;

    let stop = Arc::new(AtomicBool::new(false));
    let loaders: Vec<_> = (0..LOADERS)
        .map(|loader| {
            let mut client = hub.client()?;
            let (stop, roots) = (Arc::clone(&stop), Arc::clone(&roots));
            Ok(thread::spawn(move || {
                load(&mut client, loader, &roots, &stop)
            }))
        })
        .collect::<io::Result<_>>()?;
    let end = Instant::now() + window;
    let sampled = (|| -> io::Result<()> {
        while Instant::now() < end {
            thread::sleep(SAMPLE);
            earlier = std::mem::replace(&mut now, thread_names(pid)?);
            runtime_peak = runtime_peak.max(settled_runtime_threads(&earlier, &now));
            inotify_peak = inotify_peak.max(inotify_instances(pid)?);
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    for loader in loaders {
        loader
            .join()
            .map_err(|_| io::Error::other("a load thread panicked"))??;
    }
    sampled?;
    let inotify_last = inotify_instances(pid)?;
    Ok(Threads {
        workers,
        blocking_peak: runtime_peak - workers,
        inotify_peak: inotify_peak.max(inotify_last),
        inotify_last,
        shadow: opened,
    })
}

/// Sends reads and appends over every repository in `roots` until `stop`
/// is set. A refused append is part of the load, not a failure.
fn load(
    client: &mut crate::Client,
    loader: usize,
    roots: &[PathBuf],
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut sent = 0_usize;
    while !stop.load(Ordering::Relaxed) {
        for root in roots {
            read(client, root)?;
            match append(client, root, format!("perf-c7-{loader}-{sent}")) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Other => {}
                Err(error) => return Err(error),
            }
            sent += 1;
        }
    }
    Ok(())
}

/// The names of the threads of process `pid` by thread id, the main
/// thread aside. A thread that ends while it is read is left out.
fn thread_names(pid: u32) -> io::Result<BTreeMap<String, String>> {
    let main = pid.to_string();
    let mut names = BTreeMap::new();
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        let task = task?;
        let tid = task.file_name().to_string_lossy().into_owned();
        if tid == main {
            continue;
        }
        if let Ok(name) = fs::read_to_string(task.path().join("comm")) {
            names.insert(tid, name.trim_end().to_owned());
        }
    }
    Ok(names)
}

/// Counts the runtime threads of the sample `now`: those named
/// [`RUNTIME_THREAD`] in `now` and already so named, under the same
/// thread id, in the sample `earlier`.
///
/// A new thread carries its creator's name until it names itself from
/// inside, and the hub's `writer-<code>` and `ack-<code>` threads are
/// created by runtime threads, so for a moment they look like runtime
/// threads. Asking for the name in two samples [`SAMPLE`] apart keeps such
/// a thread out of the count; a runtime thread keeps its name for life.
fn settled_runtime_threads(
    earlier: &BTreeMap<String, String>,
    now: &BTreeMap<String, String>,
) -> usize {
    now.iter()
        .filter(|(tid, name)| {
            *name == RUNTIME_THREAD
                && earlier
                    .get(*tid)
                    .is_some_and(|before| before == RUNTIME_THREAD)
        })
        .count()
}

/// The descriptors of process `pid` that are inotify instances. A
/// descriptor closed while it is read is not counted.
fn inotify_instances(pid: u32) -> io::Result<usize> {
    let mut count = 0;
    for fd in fs::read_dir(format!("/proc/{pid}/fd"))? {
        if let Ok(link) = fs::read_link(fd?.path())
            && link.as_os_str() == INOTIFY_LINK
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Judges `measured`: a pass needs at most 2 workers, at most 16
/// blocking threads at the peak, and exactly 1 inotify instance both at
/// the peak and after the load.
#[must_use]
pub fn row(measured: &Threads) -> Row {
    Row {
        check: CHECK,
        threshold: THRESHOLD,
        measured: format!(
            "{} Tokio workers, peak {} blocking threads, {} inotify instances (peak {}){}",
            measured.workers,
            measured.blocking_peak,
            measured.inotify_last,
            measured.inotify_peak,
            served(measured.shadow.as_ref())
        ),
        pass: measured.workers <= WORKERS_LIMIT
            && measured.blocking_peak <= BLOCKING_LIMIT
            && measured.inotify_peak == 1
            && measured.inotify_last == 1,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::settled_runtime_threads;

    fn names(threads: &[(&str, &str)]) -> BTreeMap<String, String> {
        threads
            .iter()
            .map(|(tid, name)| ((*tid).to_owned(), (*name).to_owned()))
            .collect()
    }

    #[test]
    fn perf_probes_hub_c7_skips_a_new_thread_that_renames_itself() {
        let earlier = names(&[("11", "eawfd"), ("12", "eawfd")]);
        // Thread 13 was just created by a runtime thread and still carries
        // its creator's name; one sample later it has named itself.
        let appearing = names(&[("11", "eawfd"), ("12", "eawfd"), ("13", "eawfd")]);
        let renamed = names(&[("11", "eawfd"), ("12", "eawfd"), ("13", "writer-PERF0")]);
        assert_eq!(settled_runtime_threads(&earlier, &appearing), 2);
        assert_eq!(settled_runtime_threads(&appearing, &renamed), 2);
    }

    #[test]
    fn perf_probes_hub_c7_counts_a_runtime_thread_seen_in_two_samples() {
        let earlier = names(&[("11", "eawfd"), ("14", "ack-PERF0")]);
        let now = names(&[("11", "eawfd"), ("14", "ack-PERF0"), ("15", "eawfd")]);
        assert_eq!(settled_runtime_threads(&earlier, &now), 1);
        assert_eq!(settled_runtime_threads(&now, &now), 2);
        assert_eq!(settled_runtime_threads(&BTreeMap::new(), &now), 0);
    }
}
