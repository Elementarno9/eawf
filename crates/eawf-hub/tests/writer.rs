//! The per-repository writer and entity index of the hub: recovery on the
//! first request, which cuts a torn tail, checks only the last lines of
//! each segment and replays imported state into the index; writers started
//! only for a requested repository and dropped when idle; acknowledgement
//! only after the sync of each record; the busy answer of a full queue;
//! and the paced status snapshot.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eawf_hub::index::{EntityKind, RunsLoaded, is_terminal};
use eawf_hub::ops::read::read_index;
use eawf_hub::repo_state::{Phase, RepoState, Repos, Settings};
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::snapshot::{SCHEMA, STATUS_FILE, Status};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{CacheKind, Class, Instance, Repo, RuntimeKind};
use eawf_model::domain::Receipt;
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{Digest, ProjectCode, RunKey, TaskKey};
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::committed;
use eawf_store::error::StoreError;
use eawf_store::import::convert::{Counterpart, prepare};
use eawf_store::import::legacy::read_tree;
use eawf_store::log::{Log, NewRecord, verify_chain};
use eawf_store::record::{
    Body, Kind, LegacyEntity, Payload, Record, RequestStamp, RunStatusSet, StreamName,
    TaskStatusSet, WriterInfo,
};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_store::writer::Probe;
use serde_json::Value;
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The longest a test waits for a step the hub takes on its own.
const PATIENCE: Duration = Duration::from_secs(10);

/// Every record kind, so a count check misses none.
const KINDS: [Kind; 17] = [
    Kind::SegmentOpen,
    Kind::MilestoneSealed,
    Kind::CriterionEvidence,
    Kind::TaskStatus,
    Kind::RunStatus,
    Kind::ImportAlias,
    Kind::LegacyEntity,
    Kind::LegacyDecision,
    Kind::LegacyRef,
    Kind::MemoryNote,
    Kind::EntityCreated,
    Kind::EntityEdited,
    Kind::EntityStatus,
    Kind::PlanSubmitted,
    Kind::PlanApplied,
    Kind::RecordAppended,
    Kind::EvidenceRecorded,
];

fn writer_info() -> Result<WriterInfo, Box<dyn Error>> {
    Ok(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse("test")?,
    })
}

fn settings() -> Result<Settings, Box<dyn Error>> {
    Ok(Settings::new(writer_info()?))
}

fn code(text: &str) -> Result<ProjectCode, Box<dyn Error>> {
    Ok(text.parse()?)
}

fn task(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("ABC-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::ALL[number as usize % TaskStatus::ALL.len()],
            request: None,
        }),
    })
}

fn run(number: u32) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet::moved(
            format!("RUN-{number:08}").parse::<RunKey>()?,
            RunStatus::ALL[number as usize % RunStatus::ALL.len()],
            None,
        )),
    })
}

/// A managed repository in a temporary folder.
struct Fixture {
    dir: TempDir,
    repo: Repo,
    project: ProjectCode,
}

impl Fixture {
    fn new(project: &str) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join(".ea").join("state"))?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        Ok(Self {
            dir,
            repo,
            project: code(project)?,
        })
    }

    /// Appends `tasks` `task.status` records and `runs` `run.status`
    /// records through a log of its own, which it then closes.
    fn seed(&self, tasks: u32, runs: u32) -> TestResult {
        let mut log = Log::open(&self.repo, self.project.clone(), writer_info()?, |_| {})?;
        for number in 0..tasks {
            log.append(task(number)?)?;
        }
        for number in 0..runs {
            log.append(run(number)?)?;
        }
        Ok(())
    }

    fn log_dir(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?)
    }

    fn status_path(&self) -> PathBuf {
        self.dir
            .path()
            .join(".ea")
            .join("local")
            .join("cache")
            .join("snapshot")
            .join(STATUS_FILE)
    }

    /// The bytes of every file under `.ea/`, by path.
    fn ea_files(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        files_under(&self.dir.path().join(".ea"))
    }

    async fn open(&self, repos: &Arc<Repos>) -> Result<Arc<RepoState>, Box<dyn Error>> {
        Ok(repos.open(&self.project, &self.repo).await?)
    }
}

fn files_under(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files.extend(files_under(&path)?);
        } else {
            files.insert(path.clone(), fs::read(&path)?);
        }
    }
    Ok(files)
}

/// Waits until `done` holds, at most [`PATIENCE`].
async fn eventually(what: &str, mut done: impl FnMut() -> bool) -> TestResult {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting for {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// The stream and `seq` of a record, which name its line.
type LineKey = (Option<StreamName>, u64);

/// The lines made durable so far.
type Synced = Arc<Mutex<HashSet<LineKey>>>;

fn line_key(record: &Record) -> LineKey {
    (record.payload.kind().stream(), record.seq)
}

/// A probe that records which lines each sync made durable and, once
/// asked to, holds the next sync until the test releases it.
struct Recorder {
    unsynced: Vec<(PathBuf, LineKey)>,
    synced: Synced,
    syncs: Arc<Mutex<u64>>,
    hold_next: Arc<AtomicBool>,
    held: Sender<()>,
    release: Receiver<()>,
}

impl Probe for Recorder {
    fn appended(&mut self, file: &Path, record: &Record) {
        self.unsynced.push((file.to_path_buf(), line_key(record)));
    }

    fn synced(&mut self, file: &Path) -> io::Result<()> {
        if self.hold_next.swap(false, Ordering::SeqCst) {
            let _ = self.held.send(());
            // A dropped release lets the writer go on as well.
            let _ = self.release.recv();
        }
        *self.syncs.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        let mut synced = self.synced.lock().unwrap_or_else(PoisonError::into_inner);
        self.unsynced.retain(|(path, key)| {
            let durable = path == file;
            if durable {
                synced.insert(*key);
            }
            !durable
        });
        Ok(())
    }
}

/// The test's end of a [`Recorder`].
struct Controls {
    synced: Synced,
    syncs: Arc<Mutex<u64>>,
    hold_next: Arc<AtomicBool>,
    held: Receiver<()>,
    release: Sender<()>,
}

impl Controls {
    fn is_synced(&self, record: &Record) -> bool {
        self.synced
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&line_key(record))
    }

    fn syncs(&self) -> u64 {
        *self.syncs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds the writer in the sync of a lone record, so records submitted
    /// next queue up until [`Controls::release`] is sent.
    fn hold(&self, state: &RepoState) -> Result<eawf_hub::writer::Acknowledgement, Box<dyn Error>> {
        self.hold_next.store(true, Ordering::SeqCst);
        let first = state.submit(task(9_999)?)?;
        self.held.recv_timeout(PATIENCE)?;
        Ok(first)
    }
}

/// Settings whose first writer reports to a [`Recorder`].
fn recorded_settings() -> Result<(Settings, Controls), Box<dyn Error>> {
    let (held, held_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let synced = Arc::new(Mutex::new(HashSet::new()));
    let syncs = Arc::new(Mutex::new(0));
    let hold_next = Arc::new(AtomicBool::new(false));
    let recorder = Mutex::new(Some(Recorder {
        unsynced: Vec::new(),
        synced: Arc::clone(&synced),
        syncs: Arc::clone(&syncs),
        hold_next: Arc::clone(&hold_next),
        held,
        release: release_rx,
    }));
    let mut settings = settings()?;
    settings.probe = Arc::new(move |_| -> Box<dyn Probe> {
        match recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(recorder) => Box::new(recorder),
            None => Box::new(()),
        }
    });
    let controls = Controls {
        synced,
        syncs,
        hold_next,
        held: held_rx,
        release,
    };
    Ok((settings, controls))
}

/// Unpacks the legacy fixture `name` into a new temporary folder with the
/// system `tar`, fed through standard input so no path reaches it.
fn unpack(name: &str) -> Result<TempDir, Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(dir.path())
        .stdin(Stdio::from(archive))
        .status()?;
    if !status.success() {
        return Err(format!("tar could not unpack {name}: {status}").into());
    }
    Ok(dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_cuts_a_torn_state_tail_and_appends_nothing() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(5, 0)?;
    let state_path = fixture.log_dir()?.join("state.jsonl");
    let whole = fs::read(&state_path)?;
    OpenOptions::new()
        .append(true)
        .open(&state_path)?
        .write_all(b"{\"seq\": 6, \"prev\": \"sha2")?;

    let repos = Repos::new(settings()?);
    // Nothing is recovered before a request names the repository.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(fs::read(&state_path)?.len() > whole.len());

    let state = fixture.open(&repos).await?;
    assert_eq!(
        fs::read(&state_path)?,
        whole,
        "the torn tail was not cut alone"
    );
    state.read(|index| {
        assert_eq!(index.last_seq(), Some(5));
        assert_eq!(index.count(Kind::SegmentOpen), 1);
        assert_eq!(index.count(Kind::TaskStatus), 5);
    });
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_reads_only_the_last_lines_of_each_segment() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(2, 5)?;
    let run_path = fs::read_dir(fixture.log_dir()?)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("run-"))
        })
        .ok_or("a run segment")?;
    // Breaks the second line of the run segment, far from its last two:
    // a full chain check refuses it, a tail check never reads it.
    let text = fs::read_to_string(&run_path)?;
    let mut lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6);
    lines[1] = "not a log line";
    fs::write(&run_path, format!("{}\n", lines.join("\n")))?;
    assert!(verify_chain(&fixture.repo).is_err());

    let repos = Repos::new(settings()?);
    let state = fixture.open(&repos).await?;
    state.read(|index| {
        assert_eq!(index.last_seq(), Some(2));
        assert_eq!(index.count(Kind::TaskStatus), 2);
        // The run stream stays on disk until its first use.
        assert!(index.runs_loaded().is_none());
        assert_eq!(index.count(Kind::RunStatus), 0);
    });
    // Its first use reads it whole, and meets the broken line.
    let loaded = state.load_runs().await;
    assert!(
        matches!(&loaded, Err(StoreError::Chain { seq: Some(1), .. })),
        "{loaded:?}"
    );
    assert!(state.read(|index| index.runs_loaded().is_none()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_replays_imported_state_with_index_counts_equal_to_the_records()
-> TestResult {
    let dir = unpack("F5")?;
    let legacy = Repo {
        main_root: dir.path().to_path_buf(),
        class: Class::Legacy07,
    };
    let tree = read_tree(&legacy)?;
    let project = code(&tree.project.code)?;
    let conversion = prepare(&tree, Counterpart::Alone)?;
    let log = Log::open(&legacy, project.clone(), writer_info()?, |_| {})?;
    conversion.write_state(&legacy, log)?;
    conversion.write_committed(&legacy)?;
    fs::remove_dir_all(dir.path().join(".ea").join("generations"))?;
    let repo = Repo {
        main_root: dir.path().to_path_buf(),
        class: Class::Managed,
    };

    let repos = Repos::new(settings()?);
    let state = repos.open(&project, &repo).await?;
    let tiers = committed::read(&repo)?;
    let bodies: Vec<&Body> = tiers
        .state
        .iter()
        .filter_map(|record| match &record.payload {
            Payload::Inline(body) => Some(body),
            Payload::Blob { .. } => None,
        })
        .collect();
    assert_eq!(bodies.len(), tiers.state.len(), "F5 holds no blob record");
    state.read(|index| -> TestResult {
        for kind in KINDS {
            let records = bodies.iter().filter(|body| body.kind() == kind).count();
            assert_eq!(index.count(kind), records as u64, "{kind} records");
        }
        assert!(index.count(Kind::LegacyEntity) > 0);
        assert!(index.count(Kind::LegacyDecision) > 0);
        assert!(index.count(Kind::MemoryNote) > 0);
        assert!(index.count(Kind::ImportAlias) > 0);
        assert_eq!(
            index.last_seq(),
            tiers.state.last().map(|record| record.seq)
        );
        assert_eq!(index.seals().count(), 3);
        assert_eq!(index.decisions().count(), 41);

        // The last record of an entity is the one in force.
        let mut entities: BTreeMap<&str, BTreeMap<&str, &Value>> = BTreeMap::new();
        let mut decisions = BTreeMap::new();
        let mut notes = BTreeMap::new();
        for body in &bodies {
            match body {
                Body::LegacyEntity(entity) => {
                    entities
                        .entry(entity.collection.as_str())
                        .or_default()
                        .insert(entity.key.as_str(), &entity.row);
                }
                Body::ImportAlias(alias) => {
                    assert_eq!(
                        index.alias(alias.kind, &alias.old_key),
                        Some(alias.new_key.as_str())
                    );
                }
                Body::LegacyDecision(decision) => {
                    decisions.insert(decision.key.as_str(), decision);
                }
                Body::LegacyRef(legacy) => {
                    assert!(index.refs(&legacy.collection, &legacy.key).contains(legacy));
                }
                Body::MemoryNote(note) => {
                    notes.insert(note.key.as_str(), &note.row);
                }
                Body::SegmentOpen(_)
                | Body::MilestoneSealed(_)
                | Body::CriterionEvidence(_)
                | Body::TaskStatus(_)
                | Body::RunStatus(_)
                | Body::EntityCreated(_)
                | Body::EntityEdited(_)
                | Body::EntityStatus(_)
                | Body::PlanSubmitted(_)
                | Body::PlanApplied(_)
                | Body::RecordAppended(_)
                | Body::EvidenceRecorded(_)
                | Body::FindingRecorded(_)
                | Body::RunOpen(_)
                | Body::RunLaunch(_)
                | Body::RunPhase(_)
                | Body::RunSession(_)
                | Body::RunCheckpoint(_)
                | Body::RunReport(_)
                | Body::BatchStep(_)
                | Body::LoginPaused(_)
                | Body::Usage(_)
                | Body::RateLimit(_)
                | Body::RunStall(_)
                | Body::BudgetCrossing(_)
                | Body::RunError(_)
                | Body::CommitIntent(_)
                | Body::CommitDone(_)
                | Body::SandboxDecision(_)
                | Body::Notice(_)
                | Body::QuestionSet(_)
                | Body::JailPcCheck(_) => {}
            }
        }
        for (collection, rows) in &entities {
            assert_eq!(
                index.entities(collection).count(),
                rows.len(),
                "{collection} rows"
            );
            for (key, row) in rows {
                assert_eq!(
                    index.entity(collection, key),
                    Some(*row),
                    "{collection} {key}"
                );
            }
        }
        for (key, decision) in &decisions {
            assert_eq!(index.legacy_decision(key), Some(*decision));
        }
        for (key, row) in &notes {
            assert_eq!(index.memory_note(key), Some(*row));
        }
        let tasks = entities.get("task").map_or(0, BTreeMap::len);
        assert!(tasks > 0);
        assert_eq!(index.tasks().count(), tasks);
        Ok(())
    })?;
    for seal in &tiers.seals {
        let loaded = state.read(|index| index.seal(seal.milestone.as_str()).cloned());
        assert_eq!(loaded.as_ref(), Some(seal));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_starts_a_writer_only_for_the_requested_repository() -> TestResult {
    let mut fixtures = Vec::new();
    let mut registry = Registry::default();
    for number in 0..10 {
        let fixture = Fixture::new(&format!("RA{number}"))?;
        fixture.seed(2, 1)?;
        registry.repos.insert(
            fixture.project.as_str().to_owned(),
            RepoEntry {
                code: fixture.project.clone(),
                repo_id: repo_id(fixture.dir.path())?,
                main_root: fixture.dir.path().to_path_buf(),
                common_dir: None,
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            },
        );
        fixtures.push(fixture);
    }
    let before: Vec<_> = fixtures
        .iter()
        .map(Fixture::ea_files)
        .collect::<Result<_, _>>()?;

    let repos = Repos::new(settings()?);
    let entry = registry.repos.get("RA3").ok_or("RA3 is registered")?;
    let repo = Repo {
        main_root: entry.main_root.clone(),
        class: Class::Managed,
    };
    let state = repos.open(&entry.code, &repo).await?;
    assert_eq!(state.project(), &entry.code);
    assert_eq!(repos.loaded(), vec![(entry.code.clone(), Phase::Ready)]);

    let requested = &fixtures[3];
    eventually("the requested repository's snapshot", || {
        requested.status_path().exists()
    })
    .await?;
    for (fixture, before) in fixtures.iter().zip(&before) {
        if fixture.project != entry.code {
            assert_eq!(
                &fixture.ea_files()?,
                before,
                "{} was touched",
                fixture.project
            );
            assert!(!fixture.status_path().exists());
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_drops_an_idle_writer_and_recovers_on_the_next_request() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 0)?;
    let mut settings = settings()?;
    settings.idle_drop = Duration::from_millis(200);
    let repos = Repos::new(settings);

    let state = fixture.open(&repos).await?;
    let written = state.submit(task(7)?)?.await?;
    drop(state);
    eventually("the idle drop", || repos.loaded().is_empty()).await?;
    // The dropped writer released the store's lock.
    drop(Log::open(
        &fixture.repo,
        fixture.project.clone(),
        writer_info()?,
        |_| {},
    )?);

    let state = fixture.open(&repos).await?;
    state.read(|index| {
        assert_eq!(index.last_seq(), Some(written.seq));
        assert_eq!(index.count(Kind::TaskStatus), 2);
    });
    Ok(())
}

/// What the index of a repository holds about its Runs and about the
/// receipt of the Run move filed under `key`.
type RunFacts = (
    Vec<(String, RunStatus)>,
    usize,
    u64,
    Option<u64>,
    Option<(Digest, Receipt)>,
);

fn run_facts(state: &RepoState, key: &str, runs: RunsLoaded) -> RunFacts {
    state.read(|index| {
        (
            index
                .runs(runs)
                .map(|(run, status)| (run.to_owned(), status))
                .collect(),
            index.runs_live(runs),
            index.count(Kind::RunStatus),
            index.revision(EntityKind::Run, "RUN-00000001", runs),
            index
                .answered(key, runs)
                .map(|(digest, receipt)| (digest.clone(), receipt.clone())),
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_replays_run_records_after_a_restart() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 3)?;
    let mut settings = settings()?;
    settings.idle_drop = Duration::from_millis(200);
    let repos = Repos::new(settings);
    let state = fixture.open(&repos).await?;
    // A Run mutation loads the run stream before it decides.
    let runs = state.load_runs().await?;
    let key = "move-run-1";
    let request = RequestStamp::new(
        "domain.transition.apply",
        key,
        &serde_json::json!({"run": "RUN-00000001"}),
    )?;
    let moved = NewRecord {
        actor: "hub".to_owned(),
        body: Body::RunStatus(RunStatusSet::moved(
            "RUN-00000001".parse::<RunKey>()?,
            *RunStatus::ALL.last().ok_or("a Run status")?,
            Some(request),
        )),
    };
    state.submit(moved)?.await?;
    let before = run_facts(&state, key, runs);
    assert_eq!(before.0.len(), 3);
    assert_eq!(before.2, 4);
    assert_eq!(before.3, Some(2));
    assert!(before.4.is_some(), "the move filed no receipt");
    drop(state);
    eventually("the idle drop", || repos.loaded().is_empty()).await?;
    drop(repos);

    // A restarted hub recovers the repository from its log alone, and
    // takes the run stream on its first Run use.
    let restarted = Repos::new(self::settings()?);
    let state = fixture.open(&restarted).await?;
    assert_eq!(state.read(|index| index.count(Kind::RunStatus)), 0);
    let runs = state.load_runs().await?;
    assert_eq!(run_facts(&state, key, runs), before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_loads_the_run_stream_on_a_run_read_before_any_mutation() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 3)?;
    let repos = Repos::new(settings()?);
    let state = fixture.open(&repos).await?;
    assert!(state.read(|index| index.runs_loaded().is_none()));
    // Unknown, not zero, while the stream waits on disk.
    let live = |state: &RepoState| {
        state.read(|index| Status::of(index, &fixture.project, String::new()).runs_live)
    };
    assert_eq!(live(&state), None);

    // The production read path takes the stream before it reads.
    let runs = read_index(Arc::clone(&state), |index, _, runs| {
        index
            .runs(runs)
            .map(|(run, status)| (run.to_owned(), status))
            .collect::<Vec<_>>()
    })
    .await?;
    let expected: Vec<(String, RunStatus)> = (0..3)
        .map(|number| {
            (
                format!("RUN-{number:08}"),
                RunStatus::ALL[number % RunStatus::ALL.len()],
            )
        })
        .collect();
    assert_eq!(runs, expected);
    assert!(state.read(|index| index.runs_loaded().is_some()));
    let terminal = expected
        .iter()
        .filter(|(_, status)| is_terminal(*status))
        .count();
    assert_eq!(live(&state), Some(3 - terminal as u32));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_loads_the_run_stream_once_with_records_written_before() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 2)?;
    let repos = Repos::new(settings()?);
    let state = fixture.open(&repos).await?;
    // Written while the stream is deferred: on disk, not in the index.
    state.submit(run(5)?)?.await?;
    assert_eq!(state.read(|index| index.count(Kind::RunStatus)), 0);

    state.load_runs().await?;
    assert_eq!(state.read(|index| index.count(Kind::RunStatus)), 3);
    state.submit(run(6)?)?.await?;
    let runs = state.load_runs().await?;
    state.read(|index| {
        assert!(index.runs_loaded().is_some());
        assert_eq!(index.count(Kind::RunStatus), 4);
        assert_eq!(index.runs(runs).count(), 4);
    });
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_group_commit_acknowledges_each_record_only_after_its_sync() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 0)?;
    let (settings, controls) = recorded_settings()?;
    let repos = Repos::new(settings);
    let state = fixture.open(&repos).await?;
    // The Run records below reach the index once the stream is loaded.
    state.load_runs().await?;

    let first = controls.hold(&state)?;
    let mut answers = vec![first];
    for number in 0..32 {
        answers.push(state.submit(task(number)?)?);
        answers.push(state.submit(run(number)?)?);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for answer in &mut answers {
        let early = tokio::time::timeout(Duration::from_millis(1), answer).await;
        assert!(early.is_err(), "a record was acknowledged before its sync");
    }
    state.read(|index| assert_eq!(index.last_seq(), Some(1)));

    controls.release.send(())?;
    let (mut tasks, mut runs) = (0, 0);
    for answer in answers {
        let record = answer.await?;
        assert!(
            controls.is_synced(&record),
            "seq {} was acknowledged unsynced",
            record.seq
        );
        let kind = record.payload.kind();
        if kind == Kind::RunStatus {
            runs += 1;
        } else {
            tasks += 1;
        }
        // Answers come in queue order, so the index holds this record and
        // every one answered before it.
        let held = state.read(|index| {
            index.count(Kind::TaskStatus) > tasks && index.count(Kind::RunStatus) >= runs
        });
        assert!(
            held,
            "{kind} seq {} was acknowledged before the index held it",
            record.seq
        );
    }
    assert_eq!((tasks, runs), (33, 32));
    assert!(controls.syncs() >= 2);
    state.read(|index| {
        assert_eq!(index.count(Kind::TaskStatus), 1 + 1 + 32);
        assert_eq!(index.count(Kind::RunStatus), 32);
    });
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_group_commit_answers_the_4097th_queued_message_busy() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 0)?;
    let (settings, controls) = recorded_settings()?;
    let repos = Repos::new(settings);
    let state = fixture.open(&repos).await?;

    let first = controls.hold(&state)?;
    let mut queued = Vec::new();
    for number in 0..4_096 {
        queued.push(state.submit(task(number)?)?);
    }
    let refused = state.submit(task(4_096)?);
    controls.release.send(())?;
    first.await?;
    for answer in queued {
        answer.await?;
    }

    let Err(error) = refused else {
        return Err("a message past a full queue was taken".into());
    };
    assert!(matches!(&error, StoreError::Busy { project } if project.as_str() == "ABC"));
    assert_eq!(error.code(), ErrorCode::Busy);
    assert_eq!(error.code().exit(), Some(ExitCode::StateConflict));
    assert_eq!(ExitCode::StateConflict as u8, 3);
    assert_eq!(error.to_string(), "busy: ABC writer queue is full; retry");
    state.read(|index| assert_eq!(index.count(Kind::TaskStatus), 1 + 1 + 4_096));
    Ok(())
}

/// Asks `hub` for `daemon.ping` and returns the `state` it answers.
async fn ping_state(hub: &Arc<Hub>) -> Result<String, Box<dyn Error>> {
    let frame = br#"{"jsonrpc": "2.0", "id": 1, "method": "daemon.ping"}"#;
    let line = answer(hub, frame).await.ok_or("ping got no answer")?;
    let value: Value = serde_json::from_str(&line)?;
    Ok(value["result"]["state"]
        .as_str()
        .ok_or("ping answered no state")?
        .to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_recovery_ping_answers_recovering_while_a_repository_is_pending() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 0)?;
    let (mut settings, controls) = recorded_settings()?;
    settings.idle_drop = Duration::from_millis(200);
    let hub = Arc::new(Hub::new(HubParts::new(
        PeerIdentity::Uid(0),
        Repos::new(settings),
        eawf_hub::registry::RegistryTask::load(eawf_hub::registry::Identity::running(
            eawf_layout::Instance::parse("test")?,
            std::env::temp_dir().join("eawf-seam-no-registry"),
        )),
    )));
    assert_eq!(
        ping_state(&hub).await?,
        "ready",
        "a hub with nothing loaded"
    );

    let state = fixture.open(&hub.repos).await?;
    assert_eq!(ping_state(&hub).await?, "ready");
    // A held sync keeps the idle drop from finishing, so the repository
    // stays pending until the sync is released.
    let held = controls.hold(&state)?;
    drop(state);
    let repos = Arc::clone(&hub.repos);
    eventually("the idle drop to start", || {
        repos.loaded() == vec![(fixture.project.clone(), Phase::Recovering)]
    })
    .await?;
    assert_eq!(ping_state(&hub).await?, "recovering");

    controls.release.send(())?;
    held.await?;
    eventually("the idle drop to finish", || repos.loaded().is_empty()).await?;
    assert_eq!(ping_state(&hub).await?, "ready");
    Ok(())
}

/// One rewrite of `status.json` as a poller saw it.
#[derive(Debug)]
struct Sighting {
    at: Instant,
    written_at: String,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_group_commit_paces_the_status_snapshot_under_a_flood() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    fixture.seed(1, 0)?;
    let repos = Repos::new(settings()?);
    let state = fixture.open(&repos).await?;
    let path = fixture.repo.cache(CacheKind::Snapshot)?.join(STATUS_FILE);
    eventually("the first snapshot", || path.exists()).await?;

    let polling = Arc::new(AtomicBool::new(true));
    let poller = {
        let polling = Arc::clone(&polling);
        let path = path.clone();
        std::thread::spawn(move || {
            let mut sightings: Vec<Sighting> = Vec::new();
            while polling.load(Ordering::SeqCst) {
                if let Ok(text) = fs::read_to_string(&path)
                    && let Ok(value) = serde_json::from_str::<Value>(&text)
                    && let Some(written_at) = value["written_at"].as_str()
                    && sightings
                        .last()
                        .is_none_or(|last| last.written_at != written_at)
                {
                    sightings.push(Sighting {
                        at: Instant::now(),
                        written_at: written_at.to_owned(),
                    });
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            sightings
        })
    };

    let flood = Instant::now();
    let mut last = None;
    let mut number = 0;
    // A slow machine takes longer than that for enough records.
    while flood.elapsed() < Duration::from_millis(1_600) || number <= 100 {
        let mut answers = Vec::new();
        for _ in 0..32 {
            answers.push(state.submit(task(number)?)?);
            number += 1;
        }
        for answer in answers {
            last = Some(answer.await?.seq);
        }
    }
    let flooded = flood.elapsed();
    tokio::time::sleep(Duration::from_millis(700)).await;
    polling.store(false, Ordering::SeqCst);
    let sightings = poller.join().map_err(|_| "the poller panicked")?;

    let text = fs::read_to_string(&path)?;
    assert!(text.len() < 8 * 1024, "status.json is {} bytes", text.len());
    let status: Status = serde_json::from_str(&text)?;
    assert_eq!(status.schema, SCHEMA);
    assert_eq!(
        Some(status.seq),
        last,
        "the last write misses the last commit"
    );
    assert!(sightings.len() >= 3, "saw {} rewrites", sightings.len());
    let most = flooded.as_millis() / 500 + 3;
    assert!(
        sightings.len() as u128 <= most,
        "{} rewrites in {} ms",
        sightings.len(),
        flooded.as_millis()
    );
    for pair in sightings.windows(2) {
        let gap = pair[1].at.duration_since(pair[0].at);
        assert!(
            gap >= Duration::from_millis(450),
            "rewrites {gap:?} apart: {pair:?}"
        );
    }
    Ok(())
}

/// A `legacy.entity` record of `collection` whose row has `status`, asked
/// at `created_at`.
fn legacy_row(collection: &str, key: &str, status: &str, created_at: &str) -> NewRecord {
    NewRecord {
        actor: "import".to_owned(),
        body: Body::LegacyEntity(LegacyEntity {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row: serde_json::json!({
                "key": key,
                "status": status,
                "question": format!("question {key}"),
                "created_at": created_at,
            }),
        }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_counts_every_waiting_question_and_action_status() -> TestResult {
    let fixture = Fixture::new("ABC")?;
    let rows = [
        // A pending action waits once created and while shown; sealed
        // is answered.
        ("pending_action", "PA-1", "CREATED", "2026-01-05T00:00:00Z"),
        ("pending_action", "PA-2", "WAITING", "2026-01-03T00:00:00Z"),
        ("pending_action", "PA-3", "SEALED", "2026-01-01T00:00:00Z"),
        // An open question waits while open or blocked; every other
        // status is closed.
        ("open_question", "OQ-1", "open", "2026-01-04T00:00:00Z"),
        ("open_question", "OQ-2", "blocked", "2026-01-02T00:00:00Z"),
        ("open_question", "OQ-3", "answered", "2026-01-01T00:00:00Z"),
        (
            "open_question",
            "OQ-4",
            "auto_resolved",
            "2026-01-01T00:00:00Z",
        ),
        ("open_question", "OQ-5", "sealed", "2026-01-01T00:00:00Z"),
        ("open_question", "OQ-6", "dropped", "2026-01-01T00:00:00Z"),
    ];
    {
        let mut log = Log::open(
            &fixture.repo,
            fixture.project.clone(),
            writer_info()?,
            |_| {},
        )?;
        for (collection, key, status, created_at) in rows {
            log.append(legacy_row(collection, key, status, created_at))?;
        }
    }

    let repos = Repos::new(settings()?);
    let state = fixture.open(&repos).await?;
    let status = state.read(|index| Status::of(index, &fixture.project, String::new()));
    assert_eq!(status.questions_open, 4);
    let oldest = status.question_oldest.ok_or("a question waits")?;
    assert_eq!(oldest.key, "OQ-2");
    assert_eq!(oldest.title, "question OQ-2");
    assert_eq!(oldest.asked_at, "2026-01-02T00:00:00Z");
    Ok(())
}
