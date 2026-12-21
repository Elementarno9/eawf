//! Check 6, idle hub: resident memory with no repository loaded and with
//! every registered repository loaded, then the CPU time the hub spends
//! over an idle window.

use std::fs;
use std::io;
use std::thread;
use std::time::Duration;

use super::{Daemon, Opened, Repos, Row, Shadow, fixtures, read, served};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 6;

/// The pinned threshold.
pub const THRESHOLD: &str =
    "idle RSS under 30 MB unloaded and under 256 MB loaded, CPU under 0.5% over 10 idle minutes";

/// The registered repositories a probe binary loads.
pub const REPOS: usize = 10;

/// The spec's idle window.
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// The resident memory the hub must stay under with no repository loaded.
const UNLOADED_LIMIT: u64 = 30 * MB;

/// The resident memory the hub must stay under with every repository
/// loaded.
const LOADED_LIMIT: u64 = 256 * MB;

/// The share of one CPU the idle hub must stay under, in percent.
const CPU_LIMIT_PERCENT: f64 = 0.5;

/// One megabyte, as the threshold counts it.
const MB: u64 = 1_000_000;

/// The clock ticks per second `/proc/<pid>/stat` counts CPU time in: the
/// kernel's `USER_HZ`, fixed at 100 on every architecture eawf builds for.
const USER_HZ: u64 = 100;

/// Memory and CPU time of one idle hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idle {
    /// The repositories registered and then loaded.
    pub repos: usize,
    /// Resident memory once ready, before any repository is requested.
    pub unloaded_rss: u64,
    /// Resident memory once every repository has answered a read.
    pub loaded_rss: u64,
    /// The idle window.
    pub idle: Duration,
    /// The user and system CPU time the hub spent over the idle window.
    pub cpu: Duration,
    /// The shadow import among the loaded repositories.
    pub shadow: Option<Opened>,
}

impl Idle {
    /// The CPU time over the idle window as a percentage of one CPU; 0
    /// for an empty window.
    #[must_use]
    pub fn cpu_percent(&self) -> f64 {
        if self.idle.is_zero() {
            return 0.0;
        }
        self.cpu.as_secs_f64() / self.idle.as_secs_f64() * 100.0
    }
}

/// Serves `repos` repositories through a first hub, `shadow` among them
/// when given and the rest registered fresh, shuts it down, starts a
/// second hub and reads its resident memory once ready and again once
/// every repository, the shadow import included, has answered a read,
/// then reads the CPU time it spends over `idle` with no request.
///
/// # Errors
///
/// Returns the error of a fixture step, a hub that exits or misses its
/// start wait, a read the hub refuses, and a `/proc` file of the hub that
/// cannot be read or parsed.
pub fn measure(repos: usize, idle: Duration, shadow: Option<&Shadow>) -> io::Result<Idle> {
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let mut setup = Daemon::start(&home)?;
    let mut client = setup.ready()?;
    let served_repos = Repos::create(&mut client, &home, parent.path(), repos, shadow)?;
    setup.shutdown(&mut client)?;

    let mut hub = Daemon::start(&home)?;
    let mut client = hub.ready()?;
    let pid = hub.pid();
    let unloaded_rss = rss(pid)?;
    for root in &served_repos.generated {
        read(&mut client, root)?;
    }
    let opened = served_repos.open_shadow(&mut client)?;
    let loaded_rss = rss(pid)?;
    let before = cpu_time(pid)?;
    thread::sleep(idle);
    let cpu = cpu_time(pid)?.saturating_sub(before);
    Ok(Idle {
        repos: served_repos.count(),
        unloaded_rss,
        loaded_rss,
        idle,
        cpu,
        shadow: opened,
    })
}

/// The resident memory of process `pid` in bytes, from `VmRSS` of
/// `/proc/<pid>/status`.
fn rss(pid: u32) -> io::Result<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|kib| kib.trim().parse::<u64>().ok())
        .map(|kib| kib * 1024)
        .ok_or_else(|| io::Error::other(format!("no VmRSS in /proc/{pid}/status")))
}

/// The user plus system CPU time of process `pid`, from fields 14 and 15
/// of `/proc/<pid>/stat`.
fn cpu_time(pid: u32) -> io::Result<Duration> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The command name, field 2, is in parentheses and may hold spaces;
    // the fields after its closing parenthesis start at field 3.
    let ticks: Option<u64> = stat
        .rsplit_once(')')
        .map(|(_, after)| after.split_whitespace().skip(11).take(2))
        .and_then(|fields| fields.map(|field| field.parse::<u64>().ok()).sum());
    ticks
        .map(|ticks| Duration::from_millis(ticks * 1_000 / USER_HZ))
        .ok_or_else(|| io::Error::other(format!("cannot parse /proc/{pid}/stat")))
}

/// Judges `measured`: a pass needs at least one loaded repository, an
/// idle window of at least [`IDLE`], and memory and CPU under their
/// limits.
#[must_use]
pub fn row(measured: &Idle) -> Row {
    let cpu = measured.cpu_percent();
    Row {
        check: CHECK,
        threshold: THRESHOLD,
        measured: format!(
            "RSS {:.1} MB unloaded, {:.1} MB with {} repositories loaded, CPU {cpu:.3}% over {} s idle{}",
            megabytes(measured.unloaded_rss),
            megabytes(measured.loaded_rss),
            measured.repos,
            measured.idle.as_secs(),
            served(measured.shadow.as_ref())
        ),
        pass: measured.repos > 0
            && measured.idle >= IDLE
            && measured.unloaded_rss < UNLOADED_LIMIT
            && measured.loaded_rss < LOADED_LIMIT
            && cpu < CPU_LIMIT_PERCENT,
    }
}

/// `bytes` in megabytes, for the measured text.
fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / MB as f64
}
