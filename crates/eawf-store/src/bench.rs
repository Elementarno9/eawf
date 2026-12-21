//! The acknowledgement bench of the group-commit writer, shared by the
//! `ackbench` and `perf-c5` binaries.
//!
//! A run opens a fresh store in an empty folder, submits `rate * secs`
//! `state` records on a fixed open-loop schedule of `rate` per second,
//! waits for every answer on a collector thread and verifies the whole
//! chain. Latencies run from submission to the collector's receipt of the
//! answer, which the writer sends only after the group's sync; a probe on
//! the writer thread counts every acknowledgement that came before the
//! sync of its record's file.
//!
//! Perf check 5 is three such runs at 1,000 writes per second, judged on
//! each run's p99 latency, early acknowledgements and chain.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{Class, Instance, Repo};
use eawf_model::keys::{ProjectCode, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::TaskStatus;
use serde::Serialize;

use crate::error::StoreError;
use crate::log::{Log, NewRecord, verify_chain};
use crate::record::{Body, Record, TaskStatusSet, WriterInfo};
use crate::writer::{Pending, Probe, Writer};

/// The writer's group window in milliseconds, which it does not take as
/// input.
pub const WRITER_WINDOW_MS: u64 = 5;

/// The most messages in one writer group, which it does not take as input.
pub const WRITER_GROUP_MAX: u64 = 256;

/// Test only: `<n>` fails every sync after the first `n` groups of a run,
/// so a test can prove a run that fails midway is reported and cleaned up.
pub const FAULT_VAR: &str = "EAWF_ACKBENCH_FAULT_SYNC_AFTER";

/// The check number of the acknowledgement check.
pub const CHECK_5: u8 = 5;

/// The pass condition of perf check 5, printed verbatim in its row.
pub const CHECK_5_THRESHOLD: &str =
    "acknowledgement p99 under 75 ms in each of 3 runs at 1,000 writes per second for 10 s";

/// The write rate of each check 5 run, per second.
pub const CHECK_5_RATE: u64 = 1_000;

/// The length of each check 5 run in seconds.
pub const CHECK_5_SECS: u64 = 10;

/// The runs of check 5.
const CHECK_5_RUNS: usize = 3;

/// The p99 latency each check 5 run must stay under.
const CHECK_5_P99: Duration = Duration::from_millis(75);

/// Spinning only for the last stretch before a due time keeps the
/// schedule within microseconds without burning a core for the whole run.
const SPIN: Duration = Duration::from_micros(200);

/// What one run submits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Records submitted per second; above zero.
    pub rate: u64,
    /// The run length in seconds; above zero, and `rate * secs` fits `u64`.
    pub secs: u64,
    /// Fail every sync after this many groups; see [`FAULT_VAR`].
    pub fault_after: Option<usize>,
}

/// Parses the value of [`FAULT_VAR`].
///
/// # Arguments
///
/// * `value` - the variable's value, `None` when it is unset.
///
/// # Returns
///
/// The count of groups that sync before every later sync fails, `None`
/// when the variable is unset.
///
/// # Errors
///
/// Returns the message for a value that is not a whole number.
pub fn fault_after(value: Option<OsString>) -> Result<Option<usize>, String> {
    value
        .map(|value| {
            value
                .to_str()
                .and_then(|text| text.parse::<usize>().ok())
                .ok_or_else(|| format!("{FAULT_VAR} must be a count of groups"))
        })
        .transpose()
}

/// A data folder a run owns; dropping it removes the folder, so an early
/// return leaves no store behind.
#[derive(Debug)]
pub struct DataDir(Option<PathBuf>);

impl DataDir {
    /// Takes `path` as a data folder, creating it and its parents when
    /// absent.
    ///
    /// # Returns
    ///
    /// The owned folder, or `None` when `path` exists and is not an empty
    /// folder; nothing in it is touched.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a folder that cannot be read or made.
    pub fn claim(path: &Path) -> io::Result<Option<Self>> {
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
    pub fn remove(mut self) -> io::Result<()> {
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

impl Tally {
    /// Records that `seq` was written to `file` and is not yet synced.
    fn appended(&mut self, seq: u64, file: &Path) {
        // A rolled-back group's `seq` is written again, so an earlier sync
        // must not vouch for the new line.
        self.synced.remove(&seq);
        self.unsynced.insert(seq, file.to_path_buf());
        self.open_group += 1;
    }

    /// Closes the open group, if it holds a record, as a sync begins.
    fn close_group(&mut self) {
        if self.open_group > 0 {
            self.groups.push(mem::take(&mut self.open_group));
        }
    }

    /// Records that `file` is synced, which makes its written records
    /// durable.
    fn synced(&mut self, file: &Path) {
        let (done, open): (HashMap<_, _>, HashMap<_, _>) = mem::take(&mut self.unsynced)
            .into_iter()
            .partition(|(_, path)| path == file);
        self.unsynced = open;
        self.synced.extend(done.into_keys());
    }

    /// Records that `seq` was acknowledged, counting it early when its
    /// file has not been synced since it was written.
    fn acknowledged(&mut self, seq: u64) {
        if !self.synced.remove(&seq) {
            self.ack_before_sync += 1;
        }
    }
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
        self.tally.appended(record.seq, file);
    }

    fn synced(&mut self, file: &Path) -> io::Result<()> {
        self.tally.close_group();
        if self
            .fault_after
            .is_some_and(|after| self.tally.groups.len() > after)
        {
            return Err(io::Error::other(format!("sync failed by {FAULT_VAR}")));
        }
        self.tally.synced(file);
        Ok(())
    }

    fn acknowledged(&mut self, record: &Record) {
        self.tally.acknowledged(record.seq);
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        // The run waits for this tally; nothing else listens.
        let _ = self.done.send(mem::take(&mut self.tally));
    }
}

/// One submission and when it was due and sent.
struct Submitted {
    due: Instant,
    sent: Instant,
    pending: Pending,
}

/// The measurements of one run.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// Records acknowledged after their sync.
    pub acked: u64,
    /// Submissions refused because the writer's queue was full.
    pub busy: u64,
    /// Records refused, failed or unanswered by the writer.
    pub errors: u64,
    /// The size of each synced group, ascending.
    pub groups: Vec<usize>,
    /// Each acknowledged record's latency, ascending.
    pub latencies: Vec<Duration>,
    /// How far the latest submission fell behind its due time.
    pub lateness_max: Duration,
    /// Acknowledgements that came before the sync of their record's file.
    pub ack_before_sync: u64,
    /// Lines of the `state` stream, headers included, once it verified.
    pub lines: u64,
    /// Whether the whole chain verified after the run.
    pub chain_ok: bool,
}

impl Outcome {
    /// Whether every record was acknowledged after its sync and the chain
    /// verifies.
    #[must_use]
    pub const fn passed(&self) -> bool {
        self.busy == 0 && self.errors == 0 && self.ack_before_sync == 0 && self.chain_ok
    }

    /// The nearest-rank p99 of the latencies, `None` when none was taken.
    #[must_use]
    pub fn p99(&self) -> Option<Duration> {
        rank(&self.latencies, 990).copied()
    }

    /// The one-line JSON summary `ackbench` prints.
    ///
    /// # Arguments
    ///
    /// * `config` - the configuration the run used.
    ///
    /// # Returns
    ///
    /// An object with the configuration, the counts, the group sizes, the
    /// latency percentiles in milliseconds and the chain result.
    #[must_use]
    pub fn json(&self, config: &Config) -> serde_json::Value {
        let ms = |value: Option<&Duration>| value.map(|value| millis(*value));
        serde_json::json!({
            "rate": config.rate,
            "secs": config.secs,
            "window_ms": WRITER_WINDOW_MS,
            "max_group": WRITER_GROUP_MAX,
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

/// Runs the bench once in `dir`.
///
/// # Arguments
///
/// * `dir` - an existing, empty folder the run's store is opened in; it is
///   left in place for the caller to remove.
/// * `config` - the rate, length and fault seam of the run.
///
/// # Returns
///
/// The run's measurements, latencies and group sizes sorted.
///
/// # Errors
///
/// Returns the message of a store that cannot be opened, a writer that
/// cannot start, a record that cannot be built, or a collector or probe
/// that ended without its result.
pub fn run(dir: &Path, config: &Config) -> Result<Outcome, String> {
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
        fault_after: config.fault_after,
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
    let produced = produce(config, &writer, &queued, &mut busy, &mut refused);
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
    outcome.latencies.sort_unstable();
    outcome.groups.sort_unstable();
    match verify_chain(&repo) {
        Ok(summary) => {
            outcome.lines = summary.state_lines;
            outcome.chain_ok = true;
        }
        Err(error) => eprintln!("bench: chain: {error}"),
    }
    Ok(outcome)
}

/// Submits `rate * secs` records open-loop, one every `1 / rate` seconds
/// from the start, handing each answer to the collector; a busy writer
/// adds to `busy` and a stopped one to `refused`, and neither delays the
/// schedule.
///
/// # Errors
///
/// Returns the message of a record that cannot be built or a collector
/// that has gone.
fn produce(
    config: &Config,
    writer: &Writer,
    queued: &Sender<Submitted>,
    busy: &mut u64,
    refused: &mut u64,
) -> Result<(), String> {
    let start = Instant::now();
    for index in 0..config.rate * config.secs {
        let due = start + Duration::from_nanos(index * 1_000_000_000 / config.rate);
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
            request: None,
        }),
    })
}

/// Whether a perf check met its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RowOutcome {
    /// The measurement met the threshold.
    Pass,
    /// The measurement missed the threshold, or no measurement exists.
    Fail,
}

/// The one JSON row a perf probe prints, in the shape `cargo xtask perf`
/// reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    /// The check number.
    pub check: u8,
    /// The pinned threshold of the check.
    pub threshold: String,
    /// What the probe measured.
    pub measured: String,
    /// Whether the measurement met the threshold.
    pub outcome: RowOutcome,
}

/// Measures perf check 5: three runs at [`CHECK_5_RATE`] writes per
/// second, each in its own fresh folder under `root`.
///
/// A run that cannot start or finish has no outcome; its cause goes to
/// standard error.
///
/// # Arguments
///
/// * `root` - an absent or empty folder; it is created, holds the runs'
///   stores and is removed before this returns. Anything else fails every
///   run and is left untouched.
/// * `secs` - the length of each run in seconds; [`CHECK_5_SECS`] for the
///   check itself.
/// * `fault_after` - the fault seam of every run; see [`FAULT_VAR`].
///
/// # Returns
///
/// Each run's outcome in order, `None` for a run that did not finish; the
/// check's row is [`check_5_row`] of them.
#[must_use]
pub fn check_5_runs(root: &Path, secs: u64, fault_after: Option<usize>) -> Vec<Option<Outcome>> {
    let config = Config {
        rate: CHECK_5_RATE,
        secs,
        fault_after,
    };
    match DataDir::claim(root) {
        Ok(Some(dir)) => {
            let runs = (1..=CHECK_5_RUNS)
                .map(|number| {
                    run_in_fresh_folder(&root.join(format!("run-{number}")), &config)
                        .map_err(|message| eprintln!("perf-c5: run {number}: {message}"))
                        .ok()
                })
                .collect();
            if let Err(error) = dir.remove() {
                eprintln!("perf-c5: remove {}: {error}", root.display());
            }
            runs
        }
        Ok(None) => {
            eprintln!(
                "perf-c5: {} exists and is not an empty folder; it is left untouched",
                root.display()
            );
            vec![None; CHECK_5_RUNS]
        }
        Err(error) => {
            eprintln!("perf-c5: {}: {error}", root.display());
            vec![None; CHECK_5_RUNS]
        }
    }
}

/// Runs the bench once in the absent folder `dir` and removes it.
///
/// # Errors
///
/// Returns the message of a folder that exists or cannot be made, a run
/// that failed, or a folder that cannot be removed.
fn run_in_fresh_folder(dir: &Path, config: &Config) -> Result<Outcome, String> {
    let owned = DataDir::claim(dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?
        .ok_or_else(|| format!("{} exists and is not empty", dir.display()))?;
    let outcome = run(dir, config)?;
    owned
        .remove()
        .map_err(|error| format!("remove {}: {error}", dir.display()))?;
    Ok(outcome)
}

/// Judges the runs of perf check 5.
///
/// The check passes only when there are three runs and each acknowledged
/// every write after its sync, verified its chain and kept its p99 under
/// 75 ms.
///
/// # Arguments
///
/// * `runs` - each run's outcome, `None` for a run that did not finish.
///
/// # Returns
///
/// The row of check 5 with measured `p99 <a>, <b>, <c> ms; ack_before_sync
/// <n>`, where a run with no latency reads `none` and `n` sums every run;
/// `; unacknowledged <m>` and `; chain_unverified <k>` follow only when a
/// write went unacknowledged or a chain did not verify.
#[must_use]
pub fn check_5_row(runs: &[Option<Outcome>]) -> Row {
    let p99s: Vec<String> = runs
        .iter()
        .map(|run| {
            run.as_ref()
                .and_then(Outcome::p99)
                .map_or_else(|| "none".to_owned(), |p99| millis(p99).to_string())
        })
        .collect();
    let finished = runs.iter().flatten();
    let ack_before_sync: u64 = finished.clone().map(|run| run.ack_before_sync).sum();
    let unacknowledged: u64 = finished.clone().map(|run| run.busy + run.errors).sum();
    let unverified = finished.clone().filter(|run| !run.chain_ok).count();
    let mut measured = format!(
        "p99 {} ms; ack_before_sync {ack_before_sync}",
        p99s.join(", ")
    );
    if unacknowledged > 0 {
        measured.push_str(&format!("; unacknowledged {unacknowledged}"));
    }
    if unverified > 0 {
        measured.push_str(&format!("; chain_unverified {unverified}"));
    }
    let passed = runs.len() == CHECK_5_RUNS
        && runs.iter().all(|run| {
            run.as_ref()
                .is_some_and(|run| run.passed() && run.p99().is_some_and(|p99| p99 < CHECK_5_P99))
        });
    Row {
        check: CHECK_5,
        threshold: CHECK_5_THRESHOLD.to_owned(),
        measured,
        outcome: if passed {
            RowOutcome::Pass
        } else {
            RowOutcome::Fail
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::Tally;

    #[test]
    fn tally_acknowledgement_after_its_file_syncs_is_not_early() {
        let mut tally = Tally::default();
        tally.appended(1, Path::new("state.jsonl"));
        tally.appended(2, Path::new("state.jsonl"));
        tally.close_group();
        tally.synced(Path::new("state.jsonl"));
        tally.acknowledged(1);
        tally.acknowledged(2);
        assert_eq!(tally.ack_before_sync, 0);
        assert_eq!(tally.groups, [2]);
    }

    #[test]
    fn tally_acknowledgement_before_any_sync_is_early() {
        let mut tally = Tally::default();
        tally.appended(1, Path::new("state.jsonl"));
        tally.acknowledged(1);
        assert_eq!(tally.ack_before_sync, 1);
    }

    #[test]
    fn tally_acknowledgement_after_another_file_syncs_is_early() {
        let mut tally = Tally::default();
        tally.appended(1, Path::new("state.jsonl"));
        tally.appended(2, Path::new("run.jsonl"));
        tally.close_group();
        tally.synced(Path::new("run.jsonl"));
        tally.acknowledged(1);
        tally.acknowledged(2);
        assert_eq!(tally.ack_before_sync, 1);
    }

    #[test]
    fn tally_rewritten_record_needs_a_new_sync() {
        let mut tally = Tally::default();
        tally.appended(1, Path::new("state.jsonl"));
        tally.close_group();
        tally.synced(Path::new("state.jsonl"));
        // The group rolled back and its `seq` is written again.
        tally.appended(1, Path::new("state.jsonl"));
        tally.acknowledged(1);
        assert_eq!(tally.ack_before_sync, 1);
    }

    #[test]
    fn tally_second_acknowledgement_of_one_sync_is_early() {
        let mut tally = Tally::default();
        tally.appended(1, Path::new("state.jsonl"));
        tally.close_group();
        tally.synced(Path::new("state.jsonl"));
        tally.acknowledged(1);
        tally.acknowledged(1);
        assert_eq!(tally.ack_before_sync, 1);
    }
}
