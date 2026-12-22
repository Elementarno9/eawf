//! The heap a shadow load peaks at stays within [`BESIDE_INDEX`] of the
//! heap the loaded shadow keeps: the `state` stream is read one line at a
//! time and each record moves into the index, so neither the stream nor a
//! copy of its records is held beside the index. The bound does not grow
//! with the index, so a more compact index still meets it.
//!
//! The test binary counts every heap byte through its global allocator.
//! It imports the legacy fixture F5 as a shadow, grows its `state` stream
//! with copies of its legacy entity rows under fresh keys, then has a hub
//! load the shadow. This binary holds one test, so no other test
//! allocates while it measures.

use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::SystemTime;

use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::Hub;
use eawf_hub::shadow::resolve;
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_platform::alloc::Counting;
use eawf_store::committed;
use eawf_store::import::{Options, Outcome, run};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, LegacyEntity, Payload, WriterInfo};
use eawf_store::registry::Registry;
use eawf_store::writer::{Pending, Writer};

#[global_allocator]
static HEAP: Counting = Counting::new();

type TestResult = Result<(), Box<dyn Error>>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The project code of the F5 fixture.
const CODE: &str = "EAWF";

/// The instance the import and the hub run as.
const INSTANCE: &str = "test-shadow-peak";

/// The size the grown `state` stream reaches at least: large enough that
/// the index dwarfs what the hub allocates around it, small enough for a
/// debug build to load in seconds.
const STREAM_BYTES: u64 = 8 << 20;

/// The submissions in flight while the stream grows, within the writer's
/// queue.
const IN_FLIGHT: usize = 1_024;

/// The heap a load may hold beside the index it builds: the read buffer,
/// the line in flight and the record parsed from it. About twice what a
/// load of the grown stream measures; the stream held whole beside the
/// index is at least 256 times as much.
const BESIDE_INDEX: usize = 32 << 10;

/// Imports F5 as a shadow under `home` and returns the shadow folder.
fn import(root: &Path, home: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let source = root.join("source");
    fs::create_dir_all(home)?;
    fs::create_dir_all(&source)?;
    let archive = File::open(Path::new(FIXTURES).join("F5.tar.gz"))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(&source)
        .stdin(Stdio::from(archive))
        .status()?;
    if !status.success() {
        return Err(format!("tar could not unpack F5: {status}").into());
    }
    git(&source, &["init", "-q", "-b", "main"])?;
    git(&source, &["add", "-A"])?;
    git(&source, &["commit", "-q", "-m", "root"])?;
    let outcome = run(&Options {
        repo: source,
        from: None,
        shadow: true,
        dry_run: false,
        allow_old_clients: true,
        hub_home: home.to_path_buf(),
        instance: Instance::parse(INSTANCE)?,
    })?;
    if !matches!(outcome, Outcome::Imported(_)) {
        return Err(format!("the shadow import did not run: {outcome:?}").into());
    }
    Ok(home.join("shadow").join(CODE))
}

/// Runs git in `dir` with no global or system configuration and a fixed
/// identity.
fn git(dir: &Path, args: &[&str]) -> TestResult {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let email = ["fixture", "example.invalid"].join("@");
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", &email)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("git {} failed", args.join(" ")).into())
    }
}

/// Appends copies of every legacy entity row of the shadow `repo` under
/// fresh keys until its `state` stream holds [`STREAM_BYTES`], through
/// the group-commit writer, and returns the stream's size.
fn grow(repo: &Repo, writer: WriterInfo) -> Result<u64, Box<dyn Error>> {
    let rows: Vec<LegacyEntity> = committed::read(repo)?
        .state
        .into_iter()
        .filter_map(|record| match record.payload {
            Payload::Inline(Body::LegacyEntity(entity)) => Some(entity),
            Payload::Inline(_) | Payload::Blob { .. } => None,
        })
        .collect();
    if rows.is_empty() {
        return Err("F5 imports no legacy entity row".into());
    }
    let stream = repo.runtime(RuntimeKind::Log)?.join("state.jsonl");
    let log = Log::open(repo, CODE.parse()?, writer, |_| ())?;
    let writer = Writer::spawn(log, ())?;
    let mut copy = 0_u64;
    while fs::metadata(&stream)?.len() < STREAM_BYTES {
        copy += 1;
        let mut pending: Vec<Pending> = Vec::new();
        for row in &rows {
            pending.push(writer.submit(NewRecord {
                actor: "import".to_owned(),
                body: Body::LegacyEntity(LegacyEntity {
                    collection: row.collection.clone(),
                    key: format!("{}-copy{copy}", row.key),
                    row: row.row.clone(),
                }),
            })?);
            if pending.len() == IN_FLIGHT {
                for answer in pending.drain(..) {
                    answer.wait()?;
                }
            }
        }
        for answer in pending {
            answer.wait()?;
        }
    }
    writer.stop();
    Ok(fs::metadata(&stream)?.len())
}

#[tokio::test(flavor = "current_thread")]
async fn shadow_load_peak_holds_one_line_beside_the_index_it_keeps() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = fs::canonicalize(dir.path())?;
    let home = root.join("hub");
    let shadow = import(&root, &home)?;
    Registry::default().write(&home.join(REGISTRY_FILE))?;
    let instance = Instance::parse(INSTANCE)?;
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: instance.clone(),
    };
    let repo = Repo {
        main_root: shadow.clone(),
        class: Class::Managed,
    };
    let stream_bytes = grow(&repo, writer.clone())?;
    let hub = Arc::new(Hub {
        owner: PeerIdentity::Uid(0),
        dispatch: Dispatch::new(&TABLES),
        repos: Repos::new(Settings::new(writer)),
        started_at: SystemTime::now(),
        registry: RegistryTask::load(Identity::running(instance, home.clone())),
    });

    let before = HEAP.live();
    HEAP.reset_peak();
    let state = resolve(&hub, &shadow)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?
        .ok_or("the shadow folder was not recognised")?;
    let kept = HEAP.live().saturating_sub(before);
    let peak = HEAP.peak().saturating_sub(before);
    let entities = state.read(|index| index.entities("task").count());

    let beside = peak.saturating_sub(kept);
    eprintln!(
        "stream {stream_bytes} B, {entities} Tasks, kept {kept} B, peak {peak} B, beside {beside} B"
    );
    assert!(entities > 0, "the grown shadow loads its Tasks");
    assert!(
        beside <= BESIDE_INDEX,
        "the load peaked at {peak} B, {beside} B over the {kept} B it keeps"
    );
    Ok(())
}
