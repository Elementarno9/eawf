//! The group-commit writer: acknowledgement only after the sync of the
//! record's file, the group bounds, the busy answer of a full queue, and
//! the rollback of a failed group.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{ProjectCode, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord, verify_chain};
use eawf_store::record::{
    Body, Payload, Record, RunStatusSet, StreamName, TaskStatusSet, WriterInfo,
};
use eawf_store::writer::{Pending, Probe, Writer};
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// One step of the writer thread, in the order the probe saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Appended { file: PathBuf, record: Record },
    Synced { file: PathBuf },
    Acknowledged { record: Record },
}

/// A probe that reports every step and, once asked to, holds the next sync
/// until the test releases it or fails the next sync.
struct Recorder {
    events: Sender<Event>,
    hold_next: Arc<AtomicBool>,
    /// Told when a sync is held.
    held: Sender<()>,
    release: Receiver<()>,
    fail_next: Arc<AtomicBool>,
}

impl Probe for Recorder {
    fn appended(&mut self, file: &Path, record: &Record) {
        let _ = self.events.send(Event::Appended {
            file: file.to_path_buf(),
            record: record.clone(),
        });
    }

    fn synced(&mut self, file: &Path) -> io::Result<()> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("injected sync failure"));
        }
        if self.hold_next.swap(false, Ordering::SeqCst) {
            let _ = self.held.send(());
            // A dropped release lets the writer go on as well.
            let _ = self.release.recv();
        }
        let _ = self.events.send(Event::Synced {
            file: file.to_path_buf(),
        });
        Ok(())
    }

    fn acknowledged(&mut self, record: &Record) {
        let _ = self.events.send(Event::Acknowledged {
            record: record.clone(),
        });
    }
}

/// The test's end of a [`Recorder`].
struct Controls {
    events: Receiver<Event>,
    hold_next: Arc<AtomicBool>,
    /// Ready once a sync is held.
    held: Receiver<()>,
    release: Sender<()>,
    fail_next: Arc<AtomicBool>,
}

fn recorder() -> (Recorder, Controls) {
    let (events, events_rx) = mpsc::channel();
    let (held, held_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let hold_next = Arc::new(AtomicBool::new(false));
    let fail_next = Arc::new(AtomicBool::new(false));
    let probe = Recorder {
        events,
        hold_next: Arc::clone(&hold_next),
        held,
        release: release_rx,
        fail_next: Arc::clone(&fail_next),
    };
    let controls = Controls {
        events: events_rx,
        hold_next,
        held: held_rx,
        release,
        fail_next,
    };
    (probe, controls)
}

/// A managed repository in a temporary folder.
struct Fixture {
    _dir: TempDir,
    repo: Repo,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        Ok(Self { _dir: dir, repo })
    }

    fn writer(&self, probe: Recorder) -> Result<Writer, StoreError> {
        let log = Log::open(&self.repo, project()?, writer_info()?, |_| ())?;
        Writer::spawn(log, probe)
    }

    /// Every record of every segment file of `stream`, oldest first.
    fn records(&self, stream: StreamName) -> Result<Vec<Record>, Box<dyn Error>> {
        let dir = self.repo.runtime(RuntimeKind::Log)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let wanted = match stream {
                StreamName::State => name == "state.jsonl",
                StreamName::Run => name.starts_with("run-"),
            };
            if wanted {
                names.push(name);
            }
        }
        names.sort();
        let mut records = Vec::new();
        for name in names {
            let text = fs::read_to_string(dir.join(name))?;
            assert!(text.is_empty() || text.ends_with('\n'), "a torn line");
            for line in text.lines() {
                records.push(Record::parse_line(line)?);
            }
        }
        Ok(records)
    }
}

fn project() -> Result<ProjectCode, StoreError> {
    "ABC".parse().map_err(|e| encode(&e))
}

fn writer_info() -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse("default").map_err(|e| encode(&e))?,
    })
}

fn encode(error: &impl Display) -> StoreError {
    StoreError::Encode {
        kind: "fixture",
        reason: error.to_string(),
    }
}

fn task(number: u32, actor: &str) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: actor.to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("ABC-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::ALL[number as usize % TaskStatus::ALL.len()],
            request: None,
        }),
    })
}

fn run(number: u32, actor: &str) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: actor.to_owned(),
        body: Body::RunStatus(RunStatusSet {
            run: format!("RUN-{number:08}").parse::<RunKey>()?,
            status: RunStatus::ALL[number as usize % RunStatus::ALL.len()],
            request: None,
        }),
    })
}

/// The stream and `seq` that name a record.
fn key(record: &Record) -> (Option<StreamName>, u64) {
    (record.payload.kind().stream(), record.seq)
}

fn is_header(record: &Record) -> bool {
    matches!(record.payload, Payload::Inline(Body::SegmentOpen(_)))
}

/// Splits `events` into groups: each group's appends, then its syncs and
/// acknowledgements, up to the next append.
fn groups(events: &[Event]) -> Vec<&[Event]> {
    let mut groups = Vec::new();
    let mut start = 0;
    for index in 1..events.len() {
        let opens = matches!(events[index], Event::Appended { .. })
            && !matches!(events[index - 1], Event::Appended { .. });
        if opens {
            groups.push(&events[start..index]);
            start = index;
        }
    }
    if start < events.len() {
        groups.push(&events[start..]);
    }
    groups
}

fn appends(group: &[Event]) -> usize {
    group
        .iter()
        .filter(|event| matches!(event, Event::Appended { .. }))
        .count()
}

/// Submits `records` in order without waiting.
fn submit_all(writer: &Writer, records: Vec<NewRecord>) -> Result<Vec<Pending>, StoreError> {
    records
        .into_iter()
        .map(|record| writer.submit(record))
        .collect()
}

fn wait_all(pending: Vec<Pending>) -> Result<Vec<Record>, StoreError> {
    pending.into_iter().map(Pending::wait).collect()
}

/// Holds the writer in the sync of a lone `task` record, so later
/// submissions queue up until `controls.release` is sent.
fn hold_writer(writer: &Writer, controls: &Controls) -> Result<Pending, Box<dyn Error>> {
    controls.hold_next.store(true, Ordering::SeqCst);
    let first = writer.submit(task(9_999, "first")?)?;
    controls.held.recv()?;
    Ok(first)
}

#[test]
fn writer_ack_after_sync_for_every_record_of_eight_producers() -> TestResult {
    let fixture = Fixture::new()?;
    let (probe, controls) = recorder();
    let writer = fixture.writer(probe)?;
    let acked: Vec<Record> = std::thread::scope(|scope| {
        let producers: Vec<_> = (0..8_u32)
            .map(|producer| {
                let writer = &writer;
                scope.spawn(move || -> Result<Vec<Record>, String> {
                    let mut records = Vec::new();
                    for index in 0..250_u32 {
                        let number = producer * 1_000 + index;
                        let record = if index % 2 == 0 {
                            task(number, "agent")
                        } else {
                            run(number, "agent")
                        };
                        records.push(record.map_err(|e| e.to_string())?);
                    }
                    let pending = submit_all(writer, records).map_err(|e| e.to_string())?;
                    wait_all(pending).map_err(|e| e.to_string())
                })
            })
            .collect();
        let mut acked = Vec::new();
        for producer in producers {
            let records = producer.join().map_err(|_| "a producer panicked")??;
            acked.extend(records);
        }
        Ok::<_, Box<dyn Error>>(acked)
    })?;
    writer.stop();
    assert_eq!(acked.len(), 2_000);

    let events: Vec<Event> = controls.events.try_iter().collect();
    // Each acknowledgement follows a sync of the file its record went to,
    // made after the record was written.
    let mut written_to: HashMap<(Option<StreamName>, u64), (usize, &PathBuf)> = HashMap::new();
    let mut last_sync: HashMap<&PathBuf, usize> = HashMap::new();
    let mut acknowledged = 0;
    for (index, event) in events.iter().enumerate() {
        match event {
            Event::Appended { file, record } => {
                written_to.insert(key(record), (index, file));
            }
            Event::Synced { file } => {
                last_sync.insert(file, index);
            }
            Event::Acknowledged { record } => {
                let (appended, file) = written_to
                    .get(&key(record))
                    .ok_or("an acknowledgement without an append")?;
                let synced = last_sync.get(file).copied();
                assert!(
                    synced.is_some_and(|synced| synced > *appended),
                    "seq {} acknowledged before the sync of {}",
                    record.seq,
                    file.display()
                );
                acknowledged += 1;
            }
        }
    }
    assert_eq!(acknowledged, 2_000);
    for group in groups(&events) {
        let mut synced = HashSet::new();
        for event in group {
            if let Event::Synced { file } = event {
                assert!(
                    synced.insert(file),
                    "{} synced twice in a group",
                    file.display()
                );
            }
        }
    }

    // Every acknowledged record is in its file after the writer stopped.
    let mut on_disk = HashMap::new();
    for stream in [StreamName::State, StreamName::Run] {
        for record in fixture.records(stream)? {
            on_disk.insert(key(&record), record);
        }
    }
    for record in &acked {
        assert_eq!(on_disk.get(&key(record)), Some(record));
    }
    verify_chain(&fixture.repo)?;
    Ok(())
}

#[test]
fn writer_group_bounds_cap_groups_at_256_and_never_hold_a_lone_message() -> TestResult {
    let fixture = Fixture::new()?;
    let (probe, controls) = recorder();
    let writer = fixture.writer(probe)?;
    let first = hold_writer(&writer, &controls)?;
    let backlog = (0..1_000)
        .map(|number| task(number, "backlog"))
        .collect::<Result<_, _>>()?;
    let backlog = submit_all(&writer, backlog)?;
    controls.release.send(())?;
    first.wait()?;
    assert_eq!(wait_all(backlog)?.len(), 1_000);
    // A lone message is answered with no other message ever sent.
    let lone = writer.submit(task(1, "lone")?)?.wait()?;
    writer.stop();

    let events: Vec<Event> = controls.events.try_iter().collect();
    let groups = groups(&events);
    let sizes: Vec<usize> = groups.iter().map(|group| appends(group)).collect();
    let (held, rest) = sizes.split_first().ok_or("no group")?;
    let (lone_group, backlog_groups) = rest.split_last().ok_or("one group only")?;
    assert_eq!(*held, 1);
    assert_eq!(*lone_group, 1);
    assert!(backlog_groups.iter().all(|size| *size <= 256), "{sizes:?}");
    assert!(backlog_groups.len() >= 4, "{sizes:?}");
    assert_eq!(backlog_groups.iter().sum::<usize>(), 1_000);
    let backlog_syncs = groups[1..groups.len() - 1]
        .iter()
        .flat_map(|group| group.iter())
        .filter(|event| matches!(event, Event::Synced { .. }))
        .count();
    assert!(backlog_syncs < 1_000, "{backlog_syncs} syncs");
    let last = groups.last().ok_or("no group")?;
    assert!(last.contains(&Event::Acknowledged { record: lone }));
    Ok(())
}

#[test]
fn writer_busy_full_queue_refuses_with_exit_3_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let (probe, controls) = recorder();
    let writer = fixture.writer(probe)?;
    let first = hold_writer(&writer, &controls)?;
    let queued = (0..4_096)
        .map(|number| task(number, "queued"))
        .collect::<Result<_, _>>()?;
    let queued = submit_all(&writer, queued)?;
    let refused = writer.submit(task(4_096, "busy")?);
    controls.release.send(())?;
    first.wait()?;
    assert_eq!(wait_all(queued)?.len(), 4_096);
    writer.stop();

    let Err(error) = refused else {
        return Err("a submission past a full queue was taken".into());
    };
    assert!(matches!(&error, StoreError::Busy { project } if project.as_str() == "ABC"));
    assert_eq!(error.code(), ErrorCode::Busy);
    assert_eq!(error.code().exit(), Some(ExitCode::StateConflict));
    assert_eq!(ExitCode::StateConflict as u8, 3);
    assert_eq!(error.to_string(), "busy: ABC writer queue is full; retry");
    let records = fixture.records(StreamName::State)?;
    assert!(records.iter().all(|record| record.actor != "busy"));
    assert_eq!(records.len(), 1 + 1 + 4_096);
    Ok(())
}

#[test]
fn writer_failed_group_rollback_fails_every_waiter_and_the_chain_continues() -> TestResult {
    let fixture = Fixture::new()?;
    let (probe, controls) = recorder();
    let writer = fixture.writer(probe)?;
    writer.submit(run(1, "durable")?)?.wait()?;
    let held = hold_writer(&writer, &controls)?;
    let mut doomed = Vec::new();
    for number in 0..5 {
        doomed.push(task(number, "doomed")?);
        doomed.push(run(number, "doomed")?);
    }
    let doomed = submit_all(&writer, doomed)?;
    // The held sync is past its failure check; the doomed group's first
    // sync fails.
    controls.fail_next.store(true, Ordering::SeqCst);
    controls.release.send(())?;
    let held = held.wait()?;
    for pending in doomed {
        assert!(matches!(
            pending.wait(),
            Err(StoreError::GroupFailed { .. })
        ));
    }
    // No partial bytes: both files end at the last durable line.
    let state = fixture.records(StreamName::State)?;
    let runs = fixture.records(StreamName::Run)?;
    assert_eq!(state.last(), Some(&held));
    assert_eq!(
        runs.last().map(|record| record.actor.as_str()),
        Some("durable")
    );

    let after_state = writer.submit(task(7, "after")?)?.wait()?;
    let after_run = writer.submit(run(7, "after")?)?.wait()?;
    writer.stop();

    assert_eq!(after_state.seq, held.seq + 1);
    assert_eq!(after_run.seq, runs.len() as u64);
    let events: Vec<Event> = controls.events.try_iter().collect();
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::Acknowledged { record } if record.actor == "doomed"
    )));
    let state = fixture.records(StreamName::State)?;
    let runs = fixture.records(StreamName::Run)?;
    assert!(
        state
            .iter()
            .chain(&runs)
            .all(|record| record.actor != "doomed")
    );
    assert_eq!(state.iter().filter(|record| !is_header(record)).count(), 2);
    assert_eq!(runs.iter().filter(|record| !is_header(record)).count(), 2);
    verify_chain(&fixture.repo)?;
    Ok(())
}
