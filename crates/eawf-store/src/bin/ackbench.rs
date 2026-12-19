//! Measures the acknowledgement latency of the group-commit writer at a
//! fixed open-loop rate.
//!
//! Usage: `ackbench <data dir> <rate> <secs> <window ms> <max group>`.
//!
//! The bench opens a fresh store in `<data dir>`, submits `rate * secs`
//! `state` records on a fixed schedule of `rate` per second, waits for
//! every answer on a collector thread, verifies the whole chain, removes
//! `<data dir>` and prints one JSON line. Latencies run from submission to
//! the collector's receipt of the answer, which the writer sends only
//! after the group's sync; a probe on the writer thread counts every
//! acknowledgement that came before the sync of its record's file.
//!
//! The writer groups at most 256 messages within 5 ms and takes no other
//! values, so `<window ms>` and `<max group>` must be 5 and 256; they are
//! still arguments, so a recorded command line states the configuration.
//!
//! Exit status: 0 when every record was acknowledged after its sync and
//! the chain verifies; 1 when a record was refused, failed or acknowledged
//! early, the chain is broken, or the bench itself failed; 2 for a bad
//! argument or a data folder that exists and is not empty, which is left
//! untouched. The data folder is removed on every path that created it.
//!
//! Test only: `EAWF_ACKBENCH_FAULT_SYNC_AFTER=<n>` fails every sync after
//! the first `n` groups, so a test can prove the folder is removed when a
//! run fails midway.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{Class, Instance, Repo};
use eawf_model::keys::{ProjectCode, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::TaskStatus;
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord, verify_chain};
use eawf_store::record::{Body, Record, TaskStatusSet, WriterInfo};
use eawf_store::writer::{Pending, Probe, Writer};

const USAGE: &str = "usage: ackbench <data dir> <rate> <secs> <window ms> <max group>";

/// The writer's group window and size, which it does not take as input.
const WRITER_WINDOW_MS: u64 = 5;
const WRITER_GROUP_MAX: u64 = 256;

const FAULT_VAR: &str = "EAWF_ACKBENCH_FAULT_SYNC_AFTER";

/// Spinning only for the last stretch before a due time keeps the
/// schedule within microseconds without burning a core for the whole run.
const SPIN: Duration = Duration::from_micros(200);

/// The parsed command line.
struct Args {
    dir: PathBuf,
    rate: u64,
    secs: u64,
    total: u64,
    window_ms: u64,
    max_group: u64,
    fault_after: Option<usize>,
}

impl Args {
    /// Parses the five positional arguments and the fault variable.
    ///
    /// # Errors
    ///
    /// Returns the message for a missing, extra or unparsable argument, a
    /// zero rate or duration, a total over `u64`, or a window or group
    /// size the writer does not use.
    fn parse(args: &[OsString], fault: Option<OsString>) -> Result<Self, String> {
        let [dir, rate, secs, window_ms, max_group] = args else {
            return Err(format!("expected 5 arguments, got {}", args.len()));
        };
        let rate = positive("rate", rate)?;
        let secs = positive("secs", secs)?;
        let total = rate
            .checked_mul(secs)
            .ok_or_else(|| format!("rate {rate} times secs {secs} is too large"))?;
        let window_ms = positive("window ms", window_ms)?;
        let max_group = positive("max group", max_group)?;
        if window_ms != WRITER_WINDOW_MS || max_group != WRITER_GROUP_MAX {
            return Err(format!(
                "the writer groups at most {WRITER_GROUP_MAX} messages within \
                 {WRITER_WINDOW_MS} ms and takes no other values"
            ));
        }
        let fault_after = fault
            .map(|value| {
                value
                    .to_str()
                    .and_then(|text| text.parse::<usize>().ok())
                    .ok_or_else(|| format!("{FAULT_VAR} must be a count of groups"))
            })
            .transpose()?;
        Ok(Self {
            dir: PathBuf::from(dir),
            rate,
            secs,
            total,
            window_ms,
            max_group,
            fault_after,
        })
    }
}

/// Parses `value` as a whole number above zero named `name`.
fn positive(name: &str, value: &OsString) -> Result<u64, String> {
    value
        .to_str()
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|number| *number > 0)
        .ok_or_else(|| format!("{name} must be a whole number above zero"))
}

/// A data folder this run owns; dropping it removes the folder, so an
/// early return leaves no store behind.
struct DataDir(Option<PathBuf>);

impl DataDir {
    /// Takes `path` as the run's data folder, creating it when absent.
    ///
    /// Returns `Ok(None)` when `path` exists and is not an empty folder;
    /// nothing in it is touched.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be read or made.
    fn claim(path: &Path) -> io::Result<Option<Self>> {
        match fs::read_dir(path) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)?,
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => return Ok(None),
            Err(error) => return Err(error),
        }
        Ok(Some(Self(Some(path.to_path_buf()))))
    }

    /// Removes the folder and everything in it.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a removal that failed.
    fn remove(mut self) -> io::Result<()> {
        match self.0.take() {
            Some(path) => fs::remove_dir_all(path),
            None => Ok(()),
        }
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            // The error that ended the run is the one reported.
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// What the writer thread saw, handed back when the writer drops the probe.
#[derive(Default)]
struct Tally {
    /// Records written and not yet synced, by `seq`, with their file.
    unsynced: HashMap<u64, PathBuf>,
    /// Records whose file has been synced since they were written.
    synced: HashSet<u64>,
    /// Records written since the last sync.
    open_group: usize,
    /// The size of each group, in the order synced.
    groups: Vec<usize>,
    ack_before_sync: u64,
}

/// Counts groups and every acknowledgement that precedes the sync of its
/// record's file.
struct Counter {
    tally: Tally,
    fault_after: Option<usize>,
    done: Sender<Tally>,
}

impl Probe for Counter {
    fn appended(&mut self, file: &Path, record: &Record) {
        // A rolled-back group's `seq` is written again, so an earlier sync
        // must not vouch for the new line.
        self.tally.synced.remove(&record.seq);
        self.tally.unsynced.insert(record.seq, file.to_path_buf());
        self.tally.open_group += 1;
    }

    fn synced(&mut self, file: &Path) -> io::Result<()> {
        let tally = &mut self.tally;
        if tally.open_group > 0 {
            tally.groups.push(mem::take(&mut tally.open_group));
        }
        if self
            .fault_after
            .is_some_and(|after| tally.groups.len() > after)
        {
            return Err(io::Error::other(format!("sync failed by {FAULT_VAR}")));
        }
        let (done, open): (HashMap<_, _>, HashMap<_, _>) = mem::take(&mut tally.unsynced)
            .into_iter()
            .partition(|(_, path)| path == file);
        tally.unsynced = open;
        tally.synced.extend(done.into_keys());
        Ok(())
    }

    fn acknowledged(&mut self, record: &Record) {
        if !self.tally.synced.remove(&record.seq) {
            self.tally.ack_before_sync += 1;
        }
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        // The bench waits for this tally; nothing else listens.
        let _ = self.done.send(mem::take(&mut self.tally));
    }
}

/// One submission and when it was due and sent.
struct Submitted {
    due: Instant,
    sent: Instant,
    pending: Pending,
}

/// The measurements of one run, before they are printed.
struct Outcome {
    acked: u64,
    busy: u64,
    errors: u64,
    groups: Vec<usize>,
    latencies: Vec<Duration>,
    lateness_max: Duration,
    ack_before_sync: u64,
    lines: u64,
    chain_ok: bool,
}

impl Outcome {
    const fn passed(&self) -> bool {
        self.busy == 0 && self.errors == 0 && self.ack_before_sync == 0 && self.chain_ok
    }

    fn json(&mut self, args: &Args) -> serde_json::Value {
        self.latencies.sort_unstable();
        self.groups.sort_unstable();
        let ms = |value: Option<&Duration>| value.map(|value| millis(*value));
        serde_json::json!({
            "rate": args.rate,
            "secs": args.secs,
            "window_ms": args.window_ms,
            "max_group": args.max_group,
            "acked": self.acked,
            "busy": self.busy,
            "errors": self.errors,
            "groups": self.groups.len(),
            "group_p50": rank(&self.groups, 500),
            "group_max": self.groups.last(),
            "p50_ms": ms(rank(&self.latencies, 500)),
            "p90_ms": ms(rank(&self.latencies, 900)),
            "p99_ms": ms(rank(&self.latencies, 990)),
            "p999_ms": ms(rank(&self.latencies, 999)),
            "max_ms": ms(self.latencies.last()),
            "ack_before_sync": self.ack_before_sync,
            "lines": self.lines,
            "chain_ok": self.chain_ok,
            "lateness_max_ms": millis(self.lateness_max),
        })
    }
}

/// Returns the nearest-rank percentile `per_mille` of `sorted`, `None`
/// when it is empty.
fn rank<T>(sorted: &[T], per_mille: usize) -> Option<&T> {
    let at = (sorted.len() * per_mille).div_ceil(1_000).max(1);
    sorted.get(at - 1)
}

/// Returns `value` in milliseconds, kept to the microsecond.
fn millis(value: Duration) -> f64 {
    (value.as_secs_f64() * 1e6).round() / 1e3
}

/// Runs the bench in `dir`, which exists and is empty.
///
/// # Errors
///
/// Returns the message of a store that cannot be opened, a writer that
/// cannot start, a record that cannot be built, or a collector or probe
/// that ended without its result.
fn bench(args: &Args, dir: &Path) -> Result<Outcome, String> {
    let repo = Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    };
    let project: ProjectCode = "ABC".parse().map_err(|e| format!("project code: {e}"))?;
    let writer_info = WriterInfo {
        version: env!("CARGO_PKG_VERSION")
            .parse::<Version>()
            .map_err(|e| format!("version: {e}"))?,
        instance: Instance::parse("dev").map_err(|e| format!("instance: {e}"))?,
    };
    let log = Log::open(&repo, project, writer_info, |_| ()).map_err(|e| e.to_string())?;
    let (done, tally) = mpsc::channel();
    let counter = Counter {
        tally: Tally::default(),
        fault_after: args.fault_after,
        done,
    };
    let writer = Writer::spawn(log, counter).map_err(|e| e.to_string())?;

    let (queued, answers) = mpsc::channel::<Submitted>();
    let collector = thread::spawn(move || {
        answers
            .into_iter()
            .map(|submitted| {
                let answer = submitted.pending.wait();
                let received = Instant::now();
                (submitted.due, submitted.sent, received, answer)
            })
            .collect::<Vec<_>>()
    });

    let mut busy = 0;
    let mut refused = 0;
    let produced = produce(args, &writer, &queued, &mut busy, &mut refused);
    drop(queued);
    writer.stop();
    let answers = collector
        .join()
        .map_err(|_| "the collector thread panicked".to_owned())?;
    let tally = tally
        .recv()
        .map_err(|_| "the writer ended without its probe tally".to_owned())?;
    produced?;

    let mut outcome = Outcome {
        acked: 0,
        busy,
        errors: refused,
        groups: tally.groups,
        latencies: Vec::with_capacity(answers.len()),
        lateness_max: Duration::ZERO,
        ack_before_sync: tally.ack_before_sync,
        lines: 0,
        chain_ok: false,
    };
    for (due, sent, received, answer) in answers {
        outcome.lateness_max = outcome.lateness_max.max(sent - due);
        match answer {
            Ok(_) => {
                outcome.acked += 1;
                outcome.latencies.push(received - sent);
            }
            Err(_) => outcome.errors += 1,
        }
    }
    match verify_chain(&repo) {
        Ok(summary) => {
            outcome.lines = summary.state_lines;
            outcome.chain_ok = true;
        }
        Err(error) => eprintln!("ackbench: chain: {error}"),
    }
    Ok(outcome)
}

/// Submits `args.total` records open-loop, one every `1 / rate` seconds
/// from the start, handing each answer to the collector; a busy writer
/// adds to `busy` and a stopped one to `refused`, and neither delays the
/// schedule.
///
/// # Errors
///
/// Returns the message of a record that cannot be built or a collector
/// that has gone.
fn produce(
    args: &Args,
    writer: &Writer,
    queued: &Sender<Submitted>,
    busy: &mut u64,
    refused: &mut u64,
) -> Result<(), String> {
    let start = Instant::now();
    for index in 0..args.total {
        let due = start + Duration::from_nanos(index * 1_000_000_000 / args.rate);
        wait_until(due);
        let record = state_record(index)?;
        let sent = Instant::now();
        match writer.submit(record) {
            Ok(pending) => queued
                .send(Submitted { due, sent, pending })
                .map_err(|_| "the collector thread has gone".to_owned())?,
            Err(StoreError::Busy { .. }) => *busy += 1,
            Err(_) => *refused += 1,
        }
    }
    Ok(())
}

/// Sleeps, then spins, until `due`.
fn wait_until(due: Instant) {
    loop {
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if left > SPIN {
            thread::sleep(left - SPIN / 2);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Builds the `index`th record: a `task.status` line, which the `state`
/// stream carries.
///
/// # Errors
///
/// Returns the message of a task key that does not parse.
fn state_record(index: u64) -> Result<NewRecord, String> {
    let number = index % 10_000;
    let task = format!("ABC-{number:04}")
        .parse::<TaskKey>()
        .map_err(|e| format!("task key: {e}"))?;
    Ok(NewRecord {
        actor: "hub".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task,
            status: TaskStatus::Completed,
        }),
    })
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args = match Args::parse(&argv, std::env::var_os(FAULT_VAR)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("ackbench: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let dir = match DataDir::claim(&args.dir) {
        Ok(Some(dir)) => dir,
        Ok(None) => {
            eprintln!(
                "ackbench: {} exists and is not an empty folder; it is left untouched",
                args.dir.display()
            );
            return ExitCode::from(2);
        }
        Err(error) => {
            eprintln!("ackbench: {}: {error}", args.dir.display());
            return ExitCode::FAILURE;
        }
    };
    let outcome = bench(&args, &args.dir);
    let removed = dir.remove();
    let mut code = ExitCode::SUCCESS;
    match outcome {
        Ok(mut outcome) => {
            if !outcome.passed() {
                code = ExitCode::FAILURE;
            }
            println!("{}", outcome.json(&args));
        }
        Err(message) => {
            eprintln!("ackbench: {message}");
            code = ExitCode::FAILURE;
        }
    }
    if let Err(error) = removed {
        eprintln!("ackbench: remove {}: {error}", args.dir.display());
        code = ExitCode::FAILURE;
    }
    code
}
