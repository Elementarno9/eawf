//! Check 3, ping during writes: the latency of `daemon.ping` while other
//! connections flood one repository with record appends.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{Daemon, Opened, Repos, Row, Shadow, append, fixtures, millis, ping, served};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 3;

/// The pinned threshold.
pub const THRESHOLD: &str = "ping p99 under 10 ms over 1,000 pings during a 4 s write flood";

/// The length of the spec's write flood.
pub const WINDOW: Duration = Duration::from_secs(4);

/// The pings the spec sends during the flood.
pub const PINGS: usize = 1_000;

/// The connections that append records during the flood.
const FLOODERS: usize = 4;

/// The p99 latency the check must stay under.
const LIMIT: Duration = Duration::from_millis(10);

/// The pings sent during one flood and the appends it made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingFlood {
    /// The length of the flood.
    pub window: Duration,
    /// The latency of each ping, in sending order.
    pub latencies: Vec<Duration>,
    /// The record appends the hub accepted during the flood.
    pub appends: usize,
    /// The shadow import the hub held open through the flood.
    pub shadow: Option<Opened>,
}

impl PingFlood {
    /// Returns the nearest-rank 99th percentile of the ping latencies,
    /// `None` when no ping was sent.
    #[must_use]
    pub fn p99(&self) -> Option<Duration> {
        let mut sorted = self.latencies.clone();
        sorted.sort_unstable();
        let rank = (sorted.len() * 99).div_ceil(100);
        sorted.get(rank.checked_sub(1)?).copied()
    }
}

/// Starts a hub with one repository and `shadow`, when given, opened
/// beside it, floods the repository with record appends from several
/// connections for `window`, and sends `pings` pings on their own
/// connection, spread evenly over the window once the first append has
/// been accepted.
///
/// # Errors
///
/// Returns an error for `pings` above `u32::MAX`, the error of a fixture
/// step, a hub that exits or misses its start wait, a connection error, a
/// ping the hub answers with an error, a shadow read the hub refuses, and
/// a flood whose first append is not accepted within the start wait.
pub fn measure(window: Duration, pings: usize, shadow: Option<&Shadow>) -> io::Result<PingFlood> {
    let count = u32::try_from(pings).map_err(io::Error::other)?;
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let mut hub = Daemon::start(&home)?;
    let mut client = hub.ready()?;
    let repos = Repos::create(
        &mut client,
        &home,
        parent.path(),
        1 + usize::from(shadow.is_some()),
        shadow,
    )?;
    let opened = repos.open_shadow(&mut client)?;
    let repo = repos
        .generated
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("one repository was created"))?;

    let stop = Arc::new(AtomicBool::new(false));
    let (started, first_append) = mpsc::channel();
    let flooders: Vec<_> = (0..FLOODERS)
        .map(|flooder| {
            let mut writer = hub.client()?;
            let (stop, started, repo) = (Arc::clone(&stop), started.clone(), repo.clone());
            Ok(thread::spawn(move || -> io::Result<usize> {
                let mut accepted = 0;
                while !stop.load(Ordering::Relaxed) {
                    let key = format!("perf-c3-{flooder}-{accepted}");
                    match append(&mut writer, &repo, key) {
                        Ok(()) => accepted += 1,
                        // A busy writer refuses an append; the flood goes on.
                        Err(error) if error.kind() == io::ErrorKind::Other => {}
                        Err(error) => return Err(error),
                    }
                    if accepted == 1 {
                        let _ = started.send(());
                    }
                }
                Ok(accepted)
            }))
        })
        .collect::<io::Result<_>>()?;
    let flooding = first_append.recv_timeout(super::START_WAIT);

    let mut latencies = Vec::with_capacity(pings);
    let start = Instant::now();
    if flooding.is_ok() {
        for sent in 0..count {
            let due = start + window / count * sent;
            if let Some(ahead) = due.checked_duration_since(Instant::now()) {
                thread::sleep(ahead);
            }
            let sent_at = Instant::now();
            ping(&mut client)?;
            latencies.push(sent_at.elapsed());
        }
        if let Some(left) = (start + window).checked_duration_since(Instant::now()) {
            thread::sleep(left);
        }
    }
    let window = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    let mut appends = 0;
    for flooder in flooders {
        appends += flooder
            .join()
            .map_err(|_| io::Error::other("a flood thread panicked"))??;
    }
    flooding.map_err(|_| io::Error::other("no append was accepted within the start wait"))?;
    Ok(PingFlood {
        window,
        latencies,
        appends,
        shadow: opened,
    })
}

/// Judges `measured`: a pass needs at least [`PINGS`] pings over at least
/// [`WINDOW`] of flood with appends accepted, and a p99 under 10 ms.
#[must_use]
pub fn row(measured: &PingFlood) -> Row {
    let p99 = measured.p99();
    Row {
        check: CHECK,
        threshold: THRESHOLD,
        measured: format!(
            "ping p99 {} over {} pings during a {:.1} s flood of {} record appends{}",
            p99.map_or_else(|| "none".to_owned(), |p99| format!("{:.2} ms", millis(p99))),
            measured.latencies.len(),
            measured.window.as_secs_f64(),
            measured.appends,
            served(measured.shadow.as_ref())
        ),
        pass: measured.latencies.len() >= PINGS
            && measured.window >= WINDOW
            && measured.appends > 0
            && p99.is_some_and(|p99| p99 < LIMIT),
    }
}
