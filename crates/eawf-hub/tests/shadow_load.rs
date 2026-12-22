//! The shadow load streams the `state` stream into the entity index and
//! builds what the collecting read builds: the same index from an intact
//! stream and from one with a torn last line, and the same refusal, with
//! no index kept, from a stream with a `seq` gap or an unreadable line.
//!
//! Each test imports the legacy fixture F5, whose project code is EAWF,
//! into the shadow folder of a temporary hub home with the importer's
//! shadow mode, edits its `state` stream, and compares the index a hub
//! serves from the shadow with the one built from the whole stream read
//! into memory at once.
//! Literals that would read as personal data are joined at run time, so
//! this file holds none.

use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::SystemTime;

use eawf_hub::index::Index;
use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, Refusal, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::Hub;
use eawf_hub::shadow::resolve;
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::ErrorCode;
use eawf_store::committed;
use eawf_store::error::{ChainDefect, StoreError};
use eawf_store::import::{Options, Outcome, run};
use eawf_store::record::{Body, Payload, Record, WriterInfo};
use eawf_store::registry::Registry;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The project code of the F5 fixture.
const CODE: &str = "EAWF";

/// The instance every hub of these tests runs as.
const INSTANCE: &str = "test-shadow-load";

/// A hub home holding the shadow import of F5.
struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    shadow: PathBuf,
}

/// What a load built: the index, in its debug form, or the refusal's
/// code and message.
#[derive(Debug, PartialEq, Eq)]
enum Loaded {
    Index(String),
    Refused(ErrorCode, String),
}

impl Fixture {
    /// Imports F5 as a shadow into a fresh hub home.
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        let home = root.join("hub");
        let source = root.join("source");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&source)?;
        unpack("F5", &source)?;
        git(&source, &["init", "-q", "-b", "main"])?;
        git(&source, &["add", "-A"])?;
        git(&source, &["commit", "-q", "-m", "root"])?;
        let outcome = run(&Options {
            repo: source,
            from: None,
            shadow: true,
            dry_run: false,
            allow_old_clients: true,
            hub_home: home.clone(),
            instance: Instance::parse(INSTANCE)?,
        })?;
        if !matches!(outcome, Outcome::Imported(_)) {
            return Err(format!("the shadow import did not run: {outcome:?}").into());
        }
        Registry::default().write(&home.join(REGISTRY_FILE))?;
        let shadow = home.join("shadow").join(CODE);
        Ok(Self {
            _dir: dir,
            home,
            shadow,
        })
    }

    fn repo(&self) -> Repo {
        Repo {
            main_root: self.shadow.clone(),
            class: Class::Managed,
        }
    }

    fn state_stream(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo().runtime(RuntimeKind::Log)?.join("state.jsonl"))
    }

    /// Rewrites the `state` stream with `edit` applied to its lines.
    fn edit_lines(&self, edit: impl FnOnce(&mut Vec<String>)) -> TestResult {
        let path = self.state_stream()?;
        let mut lines: Vec<String> = fs::read_to_string(&path)?
            .lines()
            .map(str::to_owned)
            .collect();
        edit(&mut lines);
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(&path, text)?;
        Ok(())
    }

    /// What [`Fixture::collect`] builds or refuses.
    fn collected(&self) -> Loaded {
        self.collect().map_or_else(
            |error| Loaded::Refused(error.code(), error.to_string()),
            |index| Loaded::Index(format!("{index:?}")),
        )
    }

    /// The load of the collecting read: the whole stream read into memory
    /// at once by [`read_whole`], then each record applied in order. It
    /// shares no read code with the streamed load, so a change to how the
    /// store reads its stream shows as a difference.
    fn collect(&self) -> Result<Index, StoreError> {
        let path = self.state_stream().map_err(|error| StoreError::Io {
            path: self.shadow.clone(),
            reason: error.to_string(),
        })?;
        let state = read_whole(&path)?;
        let mut index = Index::default();
        for record in state {
            index.apply(record);
        }
        let committed = committed::read_committed(&self.repo())?;
        index.load_committed(committed.seals, committed.decisions);
        Ok(index)
    }

    /// The load a hub serving this home makes on the first request from
    /// the shadow folder.
    async fn served(&self) -> Result<Loaded, Box<dyn Error>> {
        let instance = Instance::parse(INSTANCE)?;
        let settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        });
        let hub = Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(settings),
            started_at: SystemTime::now(),
            registry: RegistryTask::load(Identity::running(instance, self.home.clone())),
        });
        let loaded = match resolve(&hub, &self.shadow).await {
            Ok(Some(state)) => Loaded::Index(state.read(|index| format!("{index:?}"))),
            Ok(None) => return Err("the shadow folder was not recognised".into()),
            Err(Refusal::Domain(error)) => {
                // A refused load keeps no registration: the next request
                // loads again and is refused again.
                let again = resolve(&hub, &self.shadow).await;
                assert!(
                    matches!(&again, Err(Refusal::Domain(next)) if next.code == error.code),
                    "{again:?}"
                );
                Loaded::Refused(error.code, error.message)
            }
            Err(Refusal::Internal(reason)) => return Err(reason.into()),
        };
        Ok(loaded)
    }
}

/// Reads the whole `state` stream at `path` into memory and returns its
/// records in file order, leaving out a last line without its LF, and
/// refuses the first line whose `seq` is not one above the line before it
/// or that fails its record shape, with the error the store's recovery
/// gives for it.
fn read_whole(path: &Path) -> Result<Vec<Record>, StoreError> {
    let bytes = fs::read(path).map_err(|error| StoreError::Io {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(Vec::new());
    };
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut records = Vec::new();
    let mut segment: Option<String> = None;
    for (expected, raw) in (0_u64..).zip(bytes[..end].split(|byte| *byte == b'\n')) {
        let chain = |segment: &Option<String>, seq, defect| StoreError::Chain {
            file: file.clone(),
            segment: segment.clone(),
            seq: Some(seq),
            defect,
        };
        let record = std::str::from_utf8(raw)
            .map_err(|error| error.to_string())
            .and_then(|text| Record::parse_line(text).map_err(|error| error.to_string()))
            .map_err(|reason| chain(&segment, expected, ChainDefect::Unreadable(reason)))?;
        if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
            segment = Some(open.segment.clone());
        }
        if record.seq != expected {
            return Err(chain(
                &segment,
                record.seq,
                ChainDefect::SeqGap { expected },
            ));
        }
        records.push(record);
    }
    Ok(records)
}

/// Unpacks the legacy fixture `name` into `dir` with the system `tar`, fed
/// through standard input so no path reaches it.
fn unpack(name: &str, dir: &Path) -> TestResult {
    let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
    let status = Command::new("tar")
        .args(["-xzf", "-"])
        .current_dir(dir)
        .stdin(Stdio::from(archive))
        .status()?;
    if !status.success() {
        return Err(format!("tar could not unpack {name}: {status}").into());
    }
    Ok(())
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

/// Returns `None` when `served` equals `expected`, else where they differ:
/// for two indexes, a window of each debug form around the first byte
/// that differs, as the whole forms run to megabytes.
fn difference(served: &Loaded, expected: &Loaded) -> Option<String> {
    if served == expected {
        return None;
    }
    let (Loaded::Index(left), Loaded::Index(right)) = (served, expected) else {
        return Some(format!("served {served:?}, expected {expected:?}"));
    };
    let at = left
        .bytes()
        .zip(right.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| left.len().min(right.len()));
    let window = |text: &str| {
        let from = (at.saturating_sub(120)..=at)
            .find(|&index| text.is_char_boundary(index))
            .unwrap_or(0);
        let to = (at + 120..text.len())
            .find(|&index| text.is_char_boundary(index))
            .unwrap_or(text.len());
        text.get(from..to).unwrap_or_default().to_owned()
    };
    Some(format!(
        "the indexes differ at byte {at}: served ...{}..., expected ...{}...",
        window(left),
        window(right)
    ))
}

/// Returns the line of `lines` at a third of the stream, past its header.
fn middle(lines: &[String]) -> usize {
    (lines.len() / 3).max(1)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_load_builds_the_index_the_collecting_read_builds() -> TestResult {
    let fixture = Fixture::new()?;
    let expected = fixture.collected();

    assert!(matches!(expected, Loaded::Index(_)), "{expected:?}");
    assert_eq!(difference(&fixture.served().await?, &expected), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_load_skips_a_torn_last_line_as_the_collecting_read_does() -> TestResult {
    let fixture = Fixture::new()?;
    let intact = fixture.collected();
    let stream = fixture.state_stream()?;
    OpenOptions::new()
        .append(true)
        .open(&stream)?
        .write_all(br#"{"seq": 999999, "kind": "task.st"#)?;
    let torn = fs::read(&stream)?;

    assert_eq!(difference(&fixture.collected(), &intact), None);
    assert_eq!(difference(&fixture.served().await?, &intact), None);
    assert_eq!(fs::read(&stream)?, torn, "the torn line stays on disk");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_load_refuses_a_seq_gap_as_the_collecting_read_does() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.edit_lines(|lines| {
        let at = middle(lines);
        lines.remove(at);
    })?;
    let refusal = fixture.collect().err();

    assert!(
        matches!(
            &refusal,
            Some(StoreError::Chain {
                defect: ChainDefect::SeqGap { .. },
                ..
            })
        ),
        "{refusal:?}"
    );
    assert_eq!(
        difference(&fixture.served().await?, &fixture.collected()),
        None
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_load_refuses_a_broken_line_as_the_collecting_read_does() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.edit_lines(|lines| {
        let at = middle(lines);
        lines[at] = r#"{"seq": "#.to_owned();
    })?;
    let refusal = fixture.collect().err();

    assert!(
        matches!(
            &refusal,
            Some(StoreError::Chain {
                defect: ChainDefect::Unreadable(_),
                ..
            })
        ),
        "{refusal:?}"
    );
    assert_eq!(
        difference(&fixture.served().await?, &fixture.collected()),
        None
    );
    Ok(())
}
