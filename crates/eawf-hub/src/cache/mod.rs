//! The rebuildable SQLite cache of the run and usage tables, filled from
//! the run stream.
//!
//! The cache holds nothing the run stream does not: a deleted file is
//! created again and refilled from the stream by the next [`Cache::fill`].
//! It has no migrations: a file whose `user_version` differs from
//! [`SCHEMA_VERSION`] is deleted and built again.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use eawf_layout::{CacheFile, Repo, RuntimeKind};
use eawf_model::keys::RunKey;
use eawf_model::runtime_ops::{RunUsageView, UsageQuality};
use eawf_store::error::StoreError;
use eawf_store::log::replay_runs;
use eawf_store::record::{Body, Payload, Record};
use rusqlite::types::Type;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use crate::index::is_terminal;

/// The schema of the tables below; a file of another version is rebuilt.
pub const SCHEMA_VERSION: i64 = 1;

/// The tables. `usage` is keyed by the reading's `seq` in the run stream,
/// which orders the readings of a lane.
const SCHEMA: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE run (
    run_key TEXT PRIMARY KEY,
    kind TEXT,
    provider TEXT,
    model TEXT,
    task_key TEXT,
    parent_run TEXT,
    session_ref TEXT,
    started_at TEXT,
    ended_at TEXT,
    status TEXT,
    exit_class TEXT,
    last_seq INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE usage (
    seq INTEGER PRIMARY KEY,
    run_key TEXT NOT NULL,
    lane TEXT NOT NULL,
    at TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_write_5m_tokens INTEGER NOT NULL,
    cache_write_1h_tokens INTEGER NOT NULL,
    cache_write_unclassed_tokens INTEGER NOT NULL,
    reasoning_tokens INTEGER NOT NULL,
    usage_source TEXT NOT NULL,
    is_cumulative INTEGER NOT NULL,
    quality TEXT NOT NULL
);
CREATE INDEX usage_by_run ON usage (run_key, seq);
";

/// The `meta` key of the `seq` of the last run stream record applied.
const LAST_SEQ: &str = "run.last_seq";

/// The `meta` key of that record's id, which tells a stream that was
/// replaced, such as by a deleted log, from the one the tables hold.
const LAST_ID: &str = "run.last_id";

/// The suffixes of the database file and of its two WAL sidecars.
const FILE_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

/// Why the cache could not be opened, filled or read.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// The run stream could not be read.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// SQLite refused the file or a statement, or a stored value is
    /// outside its column's form.
    #[error("the cache database refused: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The cache folder could not be created or an old file removed.
    #[error("cannot prepare the cache file {}: {reason}", path.display())]
    Io {
        /// The folder or file.
        path: PathBuf,
        /// The system's reason.
        reason: String,
    },
}

/// One open connection to a repository's `index.sqlite`.
#[derive(Debug)]
pub struct Cache {
    conn: Connection,
}

impl Cache {
    /// Opens the cache of `repo` in WAL mode with `synchronous=NORMAL`,
    /// creating its folder and file; a file of another
    /// [`SCHEMA_VERSION`] is deleted with its sidecars and created empty.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError::Io`] when the folder cannot be created or an
    /// old file removed, and [`CacheError::Sqlite`] when SQLite refuses
    /// the file.
    pub fn open(repo: &Repo) -> Result<Self, CacheError> {
        let path = repo
            .cache_file(CacheFile::Index)
            .map_err(|error| CacheError::Io {
                path: repo.main_root.clone(),
                reason: error.to_string(),
            })?;
        let conn = connect(&path)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == SCHEMA_VERSION {
            return Ok(Self { conn });
        }
        drop(conn);
        remove(&path)?;
        let mut conn = connect(&path)?;
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(Self { conn })
    }

    /// Brings the tables up to the run stream of `repo`: applies each
    /// record after the last one applied, or every record when the stream
    /// no longer holds that one where it was, after emptying the tables.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError::Store`] for a stream [`replay_runs`] refuses
    /// and [`CacheError::Sqlite`] for a statement SQLite refuses; nothing
    /// is changed then.
    pub fn fill(&mut self, repo: &Repo) -> Result<(), CacheError> {
        let mut records = Vec::new();
        replay_runs(&repo.runtime_path(RuntimeKind::Log), |record| {
            records.push(record);
        })?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let start = match last_applied(&tx)? {
            None => 0,
            Some((seq, id)) => match position(&records, seq) {
                Some(at) if records[at].id()?.as_str() == id => at + 1,
                Some(_) | None => {
                    tx.execute_batch("DELETE FROM run; DELETE FROM usage; DELETE FROM meta;")?;
                    0
                }
            },
        };
        let fresh = &records[start..];
        for record in fresh {
            apply(&tx, record)?;
        }
        if let Some(last) = fresh.last() {
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2), (?3, ?4)",
                params![LAST_SEQ, last.seq.to_string(), LAST_ID, last.id()?.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns the token totals of `run` over its usage readings: per
    /// lane, a cumulative reading replaces the lane's total so far and a
    /// per-turn reading adds to it; the lanes are summed. The view's
    /// quality is the least trusted among the readings, and its cap is
    /// `None`, as the run stream records no token cap.
    ///
    /// # Errors
    ///
    /// Returns [`CacheError::Sqlite`] when the query fails or a stored
    /// quality is outside its set.
    pub fn usage(&self, run: &RunKey) -> Result<RunUsageView, CacheError> {
        let mut statement = self.conn.prepare(
            "SELECT lane, is_cumulative, quality, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens, \
             cache_write_unclassed_tokens, reasoning_tokens \
             FROM usage WHERE run_key = ?1 ORDER BY seq",
        )?;
        let readings = statement.query_map([run.as_str()], |row| {
            let quality: String = row.get(2)?;
            let quality = serde_json::from_value::<UsageQuality>(Value::String(quality)).map_err(
                |error| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(error)),
            )?;
            let mut tokens = [0_u64; 7];
            for (column, count) in tokens.iter_mut().enumerate() {
                let stored: i64 = row.get(column + 3)?;
                *count = u64::try_from(stored).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        column + 3,
                        Type::Integer,
                        Box::new(error),
                    )
                })?;
            }
            Ok(Reading {
                lane: row.get(0)?,
                cumulative: row.get(1)?,
                quality,
                tokens,
            })
        })?;
        let mut lanes: BTreeMap<String, [u64; 7]> = BTreeMap::new();
        let mut quality: Option<UsageQuality> = None;
        for reading in readings {
            let reading = reading?;
            let lane = lanes.entry(reading.lane).or_default();
            if reading.cumulative {
                *lane = reading.tokens;
            } else {
                add(lane, &reading.tokens);
            }
            quality = Some(match quality {
                Some(seen) if distrust(seen) >= distrust(reading.quality) => seen,
                Some(_) | None => reading.quality,
            });
        }
        let mut total = [0_u64; 7];
        for lane in lanes.values() {
            add(&mut total, lane);
        }
        let [
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_5m_tokens,
            cache_write_1h_tokens,
            cache_write_unclassed_tokens,
            reasoning_tokens,
        ] = total;
        Ok(RunUsageView {
            run: run.clone(),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_5m_tokens,
            cache_write_1h_tokens,
            cache_write_unclassed_tokens,
            reasoning_tokens,
            quality,
            cap_tokens: None,
        })
    }
}

/// One usage row as [`Cache::usage`] folds it: the token counts in the
/// order of [`RunUsageView`]'s fields.
struct Reading {
    lane: String,
    cumulative: bool,
    quality: UsageQuality,
    tokens: [u64; 7],
}

/// Opens `path` in WAL mode with `synchronous=NORMAL`; both hold for this
/// connection, and WAL for the file from then on.
fn connect(path: &Path) -> Result<Connection, CacheError> {
    let conn = Connection::open(path)?;
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

/// Removes the database file at `path` and its WAL sidecars; a file that
/// is not there is skipped.
fn remove(path: &Path) -> Result<(), CacheError> {
    for suffix in FILE_SUFFIXES {
        let mut name = OsString::from(path.as_os_str());
        name.push(suffix);
        match fs::remove_file(&name) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CacheError::Io {
                    path: PathBuf::from(name),
                    reason: error.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Returns the `seq` and id of the last record the tables hold; `None`
/// before the first fill.
fn last_applied(tx: &Transaction<'_>) -> Result<Option<(u64, String)>, CacheError> {
    let mut statement = tx.prepare("SELECT key, value FROM meta WHERE key IN (?1, ?2)")?;
    let mut seq = None;
    let mut id = None;
    for row in statement.query_map([LAST_SEQ, LAST_ID], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (key, value) = row?;
        if key == LAST_SEQ {
            seq = Some(value.parse::<u64>().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
            })?);
        } else {
            id = Some(value);
        }
    }
    Ok(seq.zip(id))
}

/// Returns the position in `records` of the record at `seq`; `None` when
/// the stream ends before it. The run stream counts from 0 without gaps,
/// so a record's position is its `seq`.
fn position(records: &[Record], seq: u64) -> Option<usize> {
    usize::try_from(seq).ok().filter(|at| *at < records.len())
}

/// Applies one run stream record to the tables; a kind that carries no
/// Run summary or usage is skipped.
fn apply(tx: &Transaction<'_>, record: &Record) -> Result<(), CacheError> {
    // A `run` record never exceeds the blob threshold, so every one is
    // inline.
    let Payload::Inline(body) = &record.payload else {
        return Ok(());
    };
    let seq = int(record.seq)?;
    let at = record.at.as_str();
    match body {
        Body::RunOpen(open) => {
            tx.execute(
                "INSERT INTO run (run_key, kind, provider, task_key, parent_run, session_ref, \
                 started_at, last_seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (run_key) DO UPDATE SET kind = excluded.kind, \
                 provider = excluded.provider, task_key = excluded.task_key, \
                 parent_run = excluded.parent_run, session_ref = excluded.session_ref, \
                 started_at = excluded.started_at, last_seq = excluded.last_seq",
                params![
                    open.run.as_str(),
                    wire(&open.kind)?,
                    wire(&open.provider)?,
                    open.task_key.as_ref().map(ToString::to_string),
                    open.parent_run.as_ref().map(RunKey::as_str),
                    open.session_ref,
                    at,
                    seq
                ],
            )?;
        }
        Body::RunLaunch(launch) => {
            tx.execute(
                "INSERT INTO run (run_key, provider, model, last_seq) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (run_key) DO UPDATE SET provider = excluded.provider, \
                 model = excluded.model, last_seq = excluded.last_seq",
                params![
                    launch.run.as_str(),
                    wire(&launch.provider)?,
                    launch.model,
                    seq
                ],
            )?;
        }
        Body::RunSession(session) => {
            tx.execute(
                "INSERT INTO run (run_key, session_ref, last_seq) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (run_key) DO UPDATE SET session_ref = excluded.session_ref, \
                 last_seq = excluded.last_seq",
                params![session.run.as_str(), session.provider_session, seq],
            )?;
        }
        Body::RunStatus(set) => {
            let ended_at = is_terminal(set.status).then_some(at);
            let exit_class = set.exit_class.as_ref().map(wire).transpose()?;
            tx.execute(
                "INSERT INTO run (run_key, status, ended_at, exit_class, last_seq) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (run_key) DO UPDATE SET status = excluded.status, \
                 ended_at = excluded.ended_at, \
                 exit_class = coalesce(excluded.exit_class, run.exit_class), \
                 last_seq = excluded.last_seq",
                params![
                    set.run.as_str(),
                    wire(&set.status)?,
                    ended_at,
                    exit_class,
                    seq
                ],
            )?;
        }
        Body::Usage(usage) => {
            tx.execute(
                "INSERT INTO usage (seq, run_key, lane, at, model, input_tokens, output_tokens, \
                 cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens, \
                 cache_write_unclassed_tokens, reasoning_tokens, usage_source, is_cumulative, \
                 quality) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    seq,
                    usage.run.as_str(),
                    usage.lane,
                    at,
                    usage.model,
                    int(usage.input_tokens)?,
                    int(usage.output_tokens)?,
                    int(usage.cache_read_tokens)?,
                    int(usage.cache_write_5m_tokens)?,
                    int(usage.cache_write_1h_tokens)?,
                    int(usage.cache_write_unclassed_tokens)?,
                    int(usage.reasoning_tokens)?,
                    wire(&usage.usage_source)?,
                    usage.is_cumulative,
                    wire(&usage.quality)?
                ],
            )?;
        }
        Body::SegmentOpen(_)
        | Body::MilestoneSealed(_)
        | Body::CriterionEvidence(_)
        | Body::TaskStatus(_)
        | Body::ImportAlias(_)
        | Body::LegacyEntity(_)
        | Body::LegacyDecision(_)
        | Body::LegacyRef(_)
        | Body::MemoryNote(_)
        | Body::EntityCreated(_)
        | Body::EntityEdited(_)
        | Body::EntityStatus(_)
        | Body::PlanSubmitted(_)
        | Body::PlanApplied(_)
        | Body::RecordAppended(_)
        | Body::EvidenceRecorded(_)
        | Body::FindingRecorded(_)
        | Body::RunPhase(_)
        | Body::RunCheckpoint(_)
        | Body::RunReport(_)
        | Body::BatchStep(_)
        | Body::LoginPaused(_)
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
    Ok(())
}

/// Returns `value` as SQLite's signed integer.
fn int(value: u64) -> Result<i64, CacheError> {
    i64::try_from(value).map_err(|error| {
        CacheError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
}

/// Returns the wire name of the unit variant `value`, the text its column
/// holds.
fn wire<T: Serialize>(value: &T) -> Result<String, CacheError> {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => Ok(text),
        Ok(other) => Err(CacheError::Sqlite(rusqlite::Error::ToSqlConversionFailure(
            format!("{other} is not a unit variant").into(),
        ))),
        Err(error) => Err(CacheError::Sqlite(rusqlite::Error::ToSqlConversionFailure(
            Box::new(error),
        ))),
    }
}

/// Adds the counts of `more` to `total`.
fn add(total: &mut [u64; 7], more: &[u64; 7]) {
    for (count, extra) in total.iter_mut().zip(more) {
        *count = count.saturating_add(*extra);
    }
}

/// How far `quality` is distrusted: the higher, the less trusted.
const fn distrust(quality: UsageQuality) -> u8 {
    match quality {
        UsageQuality::Measured => 0,
        UsageQuality::Derived => 1,
        UsageQuality::Estimated => 2,
        UsageQuality::Unavailable => 3,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use eawf_layout::{CacheFile, Class, Instance, Repo, RuntimeKind};
    use eawf_model::error::ErrorCode;
    use eawf_model::keys::RunKey;
    use eawf_model::run::RunExitClass;
    use eawf_model::runtime_ops::{RunUsageView, UsageQuality};
    use eawf_model::status::RunStatus;
    use eawf_store::error::StoreError;
    use eawf_store::log::{Log, NewRecord};
    use eawf_store::record::{self, Body, RunSession, RunStatusSet, Usage, UsageSource};
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{Cache, CacheError, SCHEMA_VERSION};
    use crate::ops::Call;
    use crate::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::{Hub, HubParts};
    use crate::transport::PeerIdentity;

    type TestResult = Result<(), Box<dyn Error>>;

    const RUN: &str = "RUN-00000001";
    const OTHER: &str = "RUN-00000002";

    /// A managed tree `ABC` outside git, registered in a hub home beside
    /// it.
    struct Fixture {
        _root: TempDir,
        home: PathBuf,
        repo: Repo,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            let home = fs::canonicalize(root.path())?;
            let main = home.join("main");
            let repo = Repo {
                main_root: main.clone(),
                class: Class::Managed,
            };
            if let Some(folder) = repo.decisions().parent() {
                fs::create_dir_all(folder)?;
            }
            fs::write(repo.decisions(), "")?;
            fs::write(
                repo.config(),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
            let entry = RepoEntry {
                code: "ABC".parse()?,
                repo_id: repo_id(&main)?,
                main_root: main,
                common_dir: None,
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            };
            Registry {
                repos: [("ABC".to_owned(), entry)].into_iter().collect(),
                ..Registry::default()
            }
            .write(&home.join(REGISTRY_FILE))?;
            Ok(Self {
                _root: root,
                home,
                repo,
            })
        }

        /// Appends `bodies` to the repository's log, which must not be
        /// open elsewhere.
        fn append(&self, bodies: Vec<Body>) -> TestResult {
            let mut log = Log::open(
                &self.repo,
                "ABC".parse()?,
                record::WriterInfo {
                    version: env!("CARGO_PKG_VERSION").parse()?,
                    instance: Instance::parse("test-cache")?,
                },
                |_| {},
            )?;
            for body in bodies {
                log.append(NewRecord {
                    actor: "hub".to_owned(),
                    body,
                })?;
            }
            Ok(())
        }

        /// A hub serving the fixture's registry.
        fn hub(&self) -> Result<Arc<Hub>, Box<dyn Error>> {
            let instance = Instance::parse("test-cache")?;
            Ok(Arc::new(Hub::new(HubParts::new(
                PeerIdentity::Uid(0),
                Repos::new(Settings::new(record::WriterInfo {
                    version: env!("CARGO_PKG_VERSION").parse()?,
                    instance: instance.clone(),
                })),
                RegistryTask::load(Identity::running(instance, self.home.clone())),
            ))))
        }

        fn cache_path(&self) -> Result<PathBuf, Box<dyn Error>> {
            Ok(self.repo.cache_file(CacheFile::Index)?)
        }

        /// Opens and fills the cache, then reads the totals of `run`.
        fn totals(&self, run: &str) -> Result<RunUsageView, Box<dyn Error>> {
            let mut cache = Cache::open(&self.repo)?;
            cache.fill(&self.repo)?;
            Ok(cache.usage(&run.parse()?)?)
        }
    }

    /// Asks `hub` for the usage of `run` in the fixture's tree.
    async fn usage_read(
        hub: &Arc<Hub>,
        fixture: &Fixture,
        run: &str,
    ) -> Result<Value, Box<dyn Error>> {
        let params = json!({ "cwd": fixture.repo.main_root, "run": run });
        Ok(hub
            .dispatch
            .call(
                "runtime.run.usage.read",
                Call {
                    hub: Arc::clone(hub),
                    params,
                },
            )
            .await?)
    }

    fn status(run: &str, status: RunStatus) -> Result<Body, Box<dyn Error>> {
        Ok(Body::RunStatus(RunStatusSet::moved(
            run.parse()?,
            status,
            None,
        )))
    }

    /// A usage reading of `run` in `lane` whose token counts are `base`,
    /// `base + 1`, and so on in field order.
    fn reading(
        run: &str,
        lane: &str,
        base: u64,
        is_cumulative: bool,
        quality: record::UsageQuality,
    ) -> Result<Body, Box<dyn Error>> {
        Ok(Body::Usage(Usage {
            run: run.parse()?,
            lane: lane.to_owned(),
            model: "fake-model".to_owned(),
            input_tokens: base,
            output_tokens: base + 1,
            cache_read_tokens: base + 2,
            cache_write_5m_tokens: base + 3,
            cache_write_1h_tokens: base + 4,
            cache_write_unclassed_tokens: base + 5,
            reasoning_tokens: base + 6,
            usage_source: UsageSource::ProviderReceipt,
            is_cumulative,
            quality,
        }))
    }

    /// The seven token counts of `view` in field order.
    const fn tokens(view: &RunUsageView) -> [u64; 7] {
        [
            view.input_tokens,
            view.output_tokens,
            view.cache_read_tokens,
            view.cache_write_5m_tokens,
            view.cache_write_1h_tokens,
            view.cache_write_unclassed_tokens,
            view.reasoning_tokens,
        ]
    }

    /// `[base, base + 1, ...]`, the counts [`reading`] writes.
    fn counts(base: u64) -> [u64; 7] {
        [0, 1, 2, 3, 4, 5, 6].map(|step| base + step)
    }

    fn sum(a: [u64; 7], b: [u64; 7]) -> [u64; 7] {
        [0, 1, 2, 3, 4, 5, 6].map(|at| a[at] + b[at])
    }

    /// The run stream segment files of `repo`.
    fn run_segments(repo: &Repo) -> Result<Vec<PathBuf>, Box<dyn Error>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(repo.runtime_path(RuntimeKind::Log))? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("run-"))
            {
                files.push(path);
            }
        }
        Ok(files)
    }

    fn sidecar(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deleted_cache_gives_same_run_totals() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![
            status(RUN, RunStatus::Running)?,
            reading(RUN, "0", 100, true, record::UsageQuality::Measured)?,
            reading(RUN, "0", 300, true, record::UsageQuality::Measured)?,
            reading(RUN, "1", 10, false, record::UsageQuality::Derived)?,
            status(RUN, RunStatus::Completed)?,
        ])?;
        let hub = fixture.hub()?;
        let before = usage_read(&hub, &fixture, RUN).await?;
        let view: RunUsageView = serde_json::from_value(before.clone())?;
        assert_eq!(tokens(&view), sum(counts(300), counts(10)), "{before}");
        assert_eq!(view.quality, Some(UsageQuality::Derived));
        assert_eq!(view.cap_tokens, None);
        hub.repos.drain().await;

        let path = fixture.cache_path()?;
        assert!(path.is_file());
        fs::remove_file(&path)?;
        let restarted = fixture.hub()?;
        let after = usage_read(&restarted, &fixture, RUN).await?;
        assert_eq!(after, before);
        assert!(path.is_file(), "the read builds the cache again");
        restarted.repos.drain().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn usage_read_refuses_a_run_no_record_names() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![status(RUN, RunStatus::Running)?])?;
        let hub = fixture.hub()?;
        let refused = usage_read(&hub, &fixture, OTHER).await?;
        assert_eq!(refused["status"], "refused", "{refused}");
        let code: ErrorCode = serde_json::from_value(refused["errors"][0]["code"].clone())?;
        assert_eq!(code, ErrorCode::IdentityNotFound);

        let none = usage_read(&hub, &fixture, RUN).await?;
        let view: RunUsageView = serde_json::from_value(none)?;
        assert_eq!(tokens(&view), [0; 7]);
        assert_eq!(view.quality, None);
        hub.repos.drain().await;
        Ok(())
    }

    #[test]
    fn user_version_mismatch_rebuilds() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![reading(
            RUN,
            "0",
            5,
            false,
            record::UsageQuality::Measured,
        )?])?;
        assert_eq!(tokens(&fixture.totals(RUN)?), counts(5));
        {
            let raw = Connection::open(fixture.cache_path()?)?;
            raw.execute(
                "INSERT INTO usage VALUES (99, ?1, '0', 'x', 'm', 1, 1, 1, 1, 1, 1, 1, \
                 'provider_receipt', 0, 'measured')",
                [RUN],
            )?;
            raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
        }
        let rebuilt = Cache::open(&fixture.repo)?;
        let version: i64 = rebuilt
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            tokens(&rebuilt.usage(&RUN.parse()?)?),
            [0; 7],
            "the row is gone"
        );
        drop(rebuilt);
        assert_eq!(tokens(&fixture.totals(RUN)?), counts(5));
        Ok(())
    }

    #[test]
    fn cache_opens_in_wal_with_synchronous_normal() -> TestResult {
        let fixture = Fixture::new()?;
        for _ in 0..2 {
            let cache = Cache::open(&fixture.repo)?;
            let mode: String = cache
                .conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            let synchronous: i64 = cache
                .conn
                .pragma_query_value(None, "synchronous", |row| row.get(0))?;
            assert_eq!((mode.as_str(), synchronous), ("wal", 1));
        }
        let path = fixture.cache_path()?;
        assert!(
            !sidecar(&path, "-wal").exists(),
            "closing checkpoints the log"
        );
        Ok(())
    }

    #[test]
    fn cumulative_reading_replaces_its_lane_and_turn_readings_add() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![
            reading(RUN, "0", 10, false, record::UsageQuality::Measured)?,
            reading(RUN, "0", 20, false, record::UsageQuality::Measured)?,
            reading(RUN, "0", 100, true, record::UsageQuality::Measured)?,
            reading(RUN, "0", 1, false, record::UsageQuality::Estimated)?,
            reading(RUN, "1", 7, true, record::UsageQuality::Derived)?,
            reading(OTHER, "0", 1000, false, record::UsageQuality::Unavailable)?,
        ])?;
        let view = fixture.totals(RUN)?;
        assert_eq!(tokens(&view), sum(sum(counts(100), counts(1)), counts(7)));
        assert_eq!(view.run.as_str(), RUN);
        assert_eq!(view.quality, Some(UsageQuality::Estimated));
        let other = fixture.totals(OTHER)?;
        assert_eq!(tokens(&other), counts(1000));
        assert_eq!(other.quality, Some(UsageQuality::Unavailable));
        Ok(())
    }

    #[test]
    fn fill_applies_each_record_once_and_takes_later_ones() -> TestResult {
        let fixture = Fixture::new()?;
        let mut cache = Cache::open(&fixture.repo)?;
        cache.fill(&fixture.repo)?;
        assert_eq!(
            tokens(&cache.usage(&RUN.parse()?)?),
            [0; 7],
            "no stream yet"
        );

        fixture.append(vec![reading(
            RUN,
            "0",
            10,
            false,
            record::UsageQuality::Measured,
        )?])?;
        cache.fill(&fixture.repo)?;
        cache.fill(&fixture.repo)?;
        assert_eq!(tokens(&cache.usage(&RUN.parse()?)?), counts(10));

        fixture.append(vec![reading(
            RUN,
            "0",
            20,
            false,
            record::UsageQuality::Measured,
        )?])?;
        cache.fill(&fixture.repo)?;
        assert_eq!(
            tokens(&cache.usage(&RUN.parse()?)?),
            sum(counts(10), counts(20))
        );
        Ok(())
    }

    #[test]
    fn replaced_stream_refills_from_its_start() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![
            reading(RUN, "0", 10, false, record::UsageQuality::Measured)?,
            reading(RUN, "0", 20, false, record::UsageQuality::Measured)?,
        ])?;
        assert_eq!(tokens(&fixture.totals(RUN)?), sum(counts(10), counts(20)));

        // A shorter stream ends before the last record applied.
        fs::remove_dir_all(fixture.repo.runtime_path(RuntimeKind::Log))?;
        fixture.append(vec![reading(
            RUN,
            "0",
            3,
            false,
            record::UsageQuality::Measured,
        )?])?;
        assert_eq!(tokens(&fixture.totals(RUN)?), counts(3));

        // A stream as long holds another record where the last one was.
        fs::remove_dir_all(fixture.repo.runtime_path(RuntimeKind::Log))?;
        fixture.append(vec![reading(
            OTHER,
            "0",
            4,
            false,
            record::UsageQuality::Measured,
        )?])?;
        assert_eq!(tokens(&fixture.totals(RUN)?), [0; 7]);
        assert_eq!(tokens(&fixture.totals(OTHER)?), counts(4));
        Ok(())
    }

    #[test]
    fn run_rows_follow_status_session_and_exit_class() -> TestResult {
        let fixture = Fixture::new()?;
        let mut failed = RunStatusSet::moved(RUN.parse::<RunKey>()?, RunStatus::Failed, None);
        failed.exit_class = Some(RunExitClass::NoReport);
        fixture.append(vec![
            status(RUN, RunStatus::Running)?,
            Body::RunSession(RunSession {
                run: RUN.parse()?,
                provider_session: "session-1".to_owned(),
            }),
            Body::RunStatus(failed),
            status(OTHER, RunStatus::Running)?,
        ])?;
        let mut cache = Cache::open(&fixture.repo)?;
        cache.fill(&fixture.repo)?;
        let row = |run: &str| {
            cache.conn.query_row(
                "SELECT status, session_ref, exit_class, ended_at IS NOT NULL FROM run \
                 WHERE run_key = ?1",
                [run],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
        };
        assert_eq!(
            row(RUN)?,
            (
                super::wire(&RunStatus::Failed)?,
                Some("session-1".to_owned()),
                Some("no_report".to_owned()),
                true
            )
        );
        assert_eq!(
            row(OTHER)?,
            (super::wire(&RunStatus::Running)?, None, None, false)
        );
        Ok(())
    }

    #[test]
    fn fill_refuses_a_broken_stream_and_keeps_the_tables() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.append(vec![reading(
            RUN,
            "0",
            10,
            false,
            record::UsageQuality::Measured,
        )?])?;
        assert_eq!(tokens(&fixture.totals(RUN)?), counts(10));
        for segment in run_segments(&fixture.repo)? {
            let mut text = fs::read_to_string(&segment)?;
            text.push_str("{\"seq\": 1}\n");
            fs::write(&segment, text)?;
        }
        let mut cache = Cache::open(&fixture.repo)?;
        assert!(matches!(
            cache.fill(&fixture.repo),
            Err(CacheError::Store(StoreError::Chain { .. }))
        ));
        assert_eq!(tokens(&cache.usage(&RUN.parse()?)?), counts(10));
        Ok(())
    }

    #[test]
    fn usage_refuses_a_stored_quality_outside_its_set() -> TestResult {
        let fixture = Fixture::new()?;
        let cache = Cache::open(&fixture.repo)?;
        cache.conn.execute(
            "INSERT INTO usage VALUES (1, ?1, '0', 'x', 'm', 1, 1, 1, 1, 1, 1, 1, \
             'provider_receipt', 0, 'guessed')",
            [RUN],
        )?;
        assert!(matches!(
            cache.usage(&RUN.parse()?),
            Err(CacheError::Sqlite(
                rusqlite::Error::FromSqlConversionFailure(2, ..)
            ))
        ));
        Ok(())
    }
}
