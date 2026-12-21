//! Shadow imports served by the hub as read-only registrations: reads
//! answered from the shadow whatever is registered under its code, every
//! mutating operation refused before its handler with nothing written
//! under the folder, the registry left byte for byte as it was, a torn
//! last line skipped in memory only, and the registration dropped once
//! its folder is gone or it goes unrequested.
//!
//! Each test imports the legacy fixture F5, whose project code is EAWF,
//! into the shadow folder of a temporary hub home with the importer's
//! shadow mode. Literals that would read as personal data are joined at
//! run time, so this file holds none.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eawf_hub::ops::{Dispatch, TABLES};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, answer};
use eawf_hub::transport::PeerIdentity;
use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::operations::OPERATIONS;
use eawf_store::import::{Options, Outcome, run};
use eawf_store::record::WriterInfo;
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// Each entry under a folder with its modification time and, for a file,
/// its bytes.
type Stamp = BTreeMap<PathBuf, (SystemTime, Vec<u8>)>;

/// The legacy fixture trees of the store's importer tests.
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../eawf-store/tests/fixtures/legacy"
);

/// The project code of the F5 fixture.
const CODE: &str = "EAWF";

/// The Milestones F5 imports: three sealed, two still in the `state`
/// stream.
const MILESTONES: [&str; 5] = ["MLS-0100", "MLS-0105", "MLS-0106", "MLS-0110", "P21"];

/// The longest a test waits for a step the hub takes on its own.
const PATIENCE: Duration = Duration::from_secs(10);

/// The idle drop of the test that proves it; the sweep runs as often.
const IDLE_DROP: Duration = Duration::from_millis(100);

/// The pause between two looks of that test: past one idle drop and one
/// sweep.
const IDLE_GAP: Duration = Duration::from_millis(400);

/// A hub home holding the shadow import of F5, a managed clone of the
/// same project code beside it, and a hub serving that home.
struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    shadow: PathBuf,
    clone: PathBuf,
    hub: Arc<Hub>,
}

impl Fixture {
    /// Imports F5 as a shadow and makes the clone; registers the clone as
    /// EAWF when `register` is set. The hub drops a registration
    /// unrequested for `idle_drop`.
    fn new(register: bool, idle_drop: Duration) -> Result<Self, Box<dyn Error>> {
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
            instance: Instance::parse("test-shadow")?,
        })?;
        if !matches!(outcome, Outcome::Imported(_)) {
            return Err(format!("the shadow import did not run: {outcome:?}").into());
        }
        let shadow = home.join("shadow").join(CODE);
        let clone = root.join("clone");
        managed_clone(&clone)?;
        let entries = if register {
            vec![RepoEntry {
                code: CODE.parse()?,
                repo_id: repo_id(&clone.join(".git"))?,
                main_root: clone.clone(),
                common_dir: Some(clone.join(".git")),
                workspace: None,
                registered_at: "2026-01-01T00:00:00Z".parse()?,
            }]
        } else {
            Vec::new()
        };
        Registry {
            repos: entries
                .into_iter()
                .map(|entry| (entry.code.as_str().to_owned(), entry))
                .collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-shadow")?;
        let mut settings = Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        });
        settings.idle_drop = idle_drop;
        let hub = Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(settings),
            started_at: SystemTime::now(),
            registry: RegistryTask::load(Identity::running(instance, home.clone())),
        });
        Ok(Self {
            _dir: dir,
            root,
            home,
            shadow,
            clone,
            hub,
        })
    }

    /// Sends `method` with `params` in process; returns the result, or the
    /// JSON-RPC error object as an `Err`.
    async fn call(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let line = answer(&self.hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        let mut reply: Value = serde_json::from_str(&line)?;
        if let Some(error) = reply.get("error") {
            return Err(format!("{method}: rpc error {error}").into());
        }
        Ok(reply["result"].take())
    }

    /// Returns the Milestone keys `entity.list` answers from `cwd`, or the
    /// refused envelope as an `Err`.
    async fn milestones(&self, cwd: &Path) -> Result<BTreeSet<String>, Box<dyn Error>> {
        let listed = self
            .call("entity.list", json!({"cwd": cwd, "group": "milestone"}))
            .await?;
        let rows = listed["rows"]
            .as_array()
            .ok_or_else(|| format!("entity.list answered no rows: {listed}"))?;
        Ok(rows
            .iter()
            .filter_map(|row| row["key"].as_str().map(str::to_owned))
            .collect())
    }

    /// Returns the code of the one refusal `entity.list` answers from
    /// `cwd`.
    async fn list_refusal(&self, cwd: &Path) -> Result<String, Box<dyn Error>> {
        let listed = self
            .call("entity.list", json!({"cwd": cwd, "group": "milestone"}))
            .await?;
        assert_eq!(listed["status"], "refused", "{listed}");
        Ok(listed["errors"][0]["code"]
            .as_str()
            .ok_or("no refusal code")?
            .to_owned())
    }

    fn state_stream(&self) -> Result<PathBuf, Box<dyn Error>> {
        Ok(managed(&self.shadow)
            .runtime(RuntimeKind::Log)?
            .join("state.jsonl"))
    }
}

fn managed(root: &Path) -> Repo {
    Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    }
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

/// Makes `dir` a managed git checkout of EAWF holding no entity, whose
/// configuration file sets the project code on another line than the
/// shadow's does.
fn managed_clone(dir: &Path) -> TestResult {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "-q", "-b", "main"])?;
    let repo = managed(dir);
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!(
            "# the clone\n# of the shadow\n# code\n\nschema_version = \"2.0\"\n\n[project]\ncode = \"{CODE}\"\n"
        ),
    )?;
    Ok(())
}

/// Every entry under `dir` with its modification time and, for a file,
/// its bytes.
fn stamp(dir: &Path) -> Result<Stamp, Box<dyn Error>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        found.insert(
            folder.clone(),
            (fs::metadata(&folder)?.modified()?, Vec::new()),
        );
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(
                    path.clone(),
                    (fs::metadata(&path)?.modified()?, fs::read(&path)?),
                );
            }
        }
    }
    Ok(found)
}

fn milestone_set() -> BTreeSet<String> {
    MILESTONES.iter().map(|key| (*key).to_owned()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_reads_only_answers_reads_refuses_every_mutation_and_writes_nothing() -> TestResult {
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    let before = stamp(&fixture.shadow)?;

    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());
    let subfolder = managed(&fixture.shadow).runtime(RuntimeKind::Log)?;
    assert_eq!(
        fixture.milestones(&subfolder).await?,
        milestone_set(),
        "a directory inside the shadow resolves to it"
    );
    assert_eq!(
        fixture.milestones(&fixture.clone).await?,
        BTreeSet::new(),
        "the registered clone of the same code is served beside it"
    );
    let shadow_state = repo_for(&fixture.hub, &fixture.shadow)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    let clone_state = repo_for(&fixture.hub, &fixture.clone)
        .await
        .map_err(|refusal| format!("{refusal:?}"))?;
    assert_eq!(shadow_state.repo().main_root, fixture.shadow);
    assert_eq!(clone_state.repo().main_root, fixture.clone);

    let repos = fixture
        .call(
            "projection.read",
            json!({"route": "repo.list", "cwd": fixture.shadow}),
        )
        .await?;
    let rows = repos["rows"]
        .as_array()
        .ok_or("repo.list answered no rows")?;
    assert_eq!(rows.len(), 1, "{repos}");
    assert_eq!(rows[0]["key"], CODE);
    assert_eq!(
        rows[0]["facts"]["main_root"],
        fixture.clone.display().to_string()
    );

    let expected = format!(
        "{CODE} at {} is a shadow import; it answers reads only",
        fixture.shadow.display()
    );
    let mutating: Vec<&str> = OPERATIONS
        .iter()
        .filter(|operation| operation.mutating)
        .map(|operation| operation.name)
        .collect();
    assert!(
        mutating.len() > 30,
        "the index marks {} mutating",
        mutating.len()
    );
    for method in mutating {
        let refused = fixture
            .call(
                method,
                json!({"cwd": fixture.shadow, "idempotency_key": method}),
            )
            .await?;
        assert_eq!(refused["status"], "refused", "{method}: {refused}");
        assert_eq!(refused["operation"], method);
        assert_eq!(
            refused["errors"][0]["code"], "repo_not_registered",
            "{method}"
        );
        assert_eq!(
            refused["errors"][0]["message"],
            expected.as_str(),
            "{method}"
        );
    }
    assert_eq!(
        ErrorCode::RepoNotRegistered.exit(),
        Some(ExitCode::UserError)
    );
    // A mutation from the clone still reaches its handler.
    let from_clone = fixture
        .call(
            "store.upgrade",
            json!({"idempotency_key": "upgrade", "code": CODE}),
        )
        .await?;
    assert_ne!(from_clone["status"], "refused", "{from_clone}");

    assert_eq!(
        stamp(&fixture.shadow)?,
        before,
        "nothing under the shadow changed"
    );
    let owner_files: Vec<&PathBuf> = before
        .keys()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name == "owner.json" || name == "writer.lock")
        })
        .collect();
    assert!(owner_files.is_empty(), "{owner_files:?}");
    Ok(())
}

/// Returns the 1-based line of the configuration file under `root` that
/// sets the project code.
fn code_line(root: &Path) -> Result<String, Box<dyn Error>> {
    let text = fs::read_to_string(managed(root).config())?;
    let index = text
        .lines()
        .position(|line| line.trim_start().starts_with("code"))
        .ok_or("no project code line")?;
    Ok((index + 1).to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_reads_only_route_reads_answer_the_shadow_folder_not_the_registered_clone()
-> TestResult {
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    let (shadow_line, clone_line) = (code_line(&fixture.shadow)?, code_line(&fixture.clone)?);
    assert_ne!(shadow_line, clone_line, "the two files differ");

    for (cwd, expected) in [
        (&fixture.shadow, &shadow_line),
        (&fixture.clone, &clone_line),
    ] {
        let config = fixture
            .call("projection.read", json!({"route": "config", "cwd": cwd}))
            .await?;
        let rows = config["rows"]
            .as_array()
            .ok_or_else(|| format!("config answered no rows: {config}"))?;
        let code = rows
            .iter()
            .find(|row| row["key"] == "project.code")
            .ok_or("no project.code row")?;
        assert_eq!(
            code["facts"]["line"],
            expected.as_str(),
            "from {}",
            cwd.display()
        );
        assert_eq!(code["facts"]["value"], format!("\"{CODE}\""));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_reads_only_answer_no_git_facts_inside_a_parent_git_repository() -> TestResult {
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    git(&fixture.home, &["init", "-q", "-b", "main"])?;
    git(
        &fixture.home,
        &["commit", "-q", "--allow-empty", "-m", "root"],
    )?;

    let worktrees = fixture
        .call(
            "projection.read",
            json!({"route": "worktrees", "cwd": fixture.shadow}),
        )
        .await?;
    assert_eq!(worktrees["route"], "worktrees", "{worktrees}");
    assert_eq!(
        worktrees["rows"],
        json!([]),
        "the parent repository's checkouts are not the shadow's"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_refuses_registering_or_moving_onto_a_shadow_folder() -> TestResult {
    let unregistered = Fixture::new(false, Duration::from_secs(30 * 60))?;
    let registry_file = unregistered.home.join(REGISTRY_FILE);
    let (registry_before, shadow_before) =
        (fs::read(&registry_file)?, stamp(&unregistered.shadow)?);
    let expected = format!(
        "{CODE} at {} is a shadow import; it answers reads only",
        unregistered.shadow.display()
    );
    let log_dir = managed(&unregistered.shadow).runtime(RuntimeKind::Log)?;
    for path in [&unregistered.shadow, &log_dir] {
        let added = unregistered
            .call("repo.add", json!({"idempotency_key": "add", "path": path}))
            .await?;
        assert_eq!(added["status"], "refused", "{added}");
        assert_eq!(added["errors"][0]["code"], "repo_not_registered");
        assert_eq!(added["errors"][0]["message"], expected.as_str());
    }
    assert_eq!(fs::read(&registry_file)?, registry_before);
    assert_eq!(stamp(&unregistered.shadow)?, shadow_before);

    let registered = Fixture::new(true, Duration::from_secs(30 * 60))?;
    let registry_file = registered.home.join(REGISTRY_FILE);
    let (registry_before, shadow_before) = (fs::read(&registry_file)?, stamp(&registered.shadow)?);
    let moved = registered
        .call(
            "repo.move",
            json!({"idempotency_key": "move", "code": CODE, "path": registered.shadow}),
        )
        .await?;
    assert_eq!(moved["status"], "refused", "{moved}");
    assert_eq!(moved["errors"][0]["code"], "repo_not_registered");
    assert_eq!(fs::read(&registry_file)?, registry_before);
    assert_eq!(stamp(&registered.shadow)?, shadow_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_refuses_a_shadow_of_a_newer_store_format() -> TestResult {
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    let stream = fixture.state_stream()?;
    let newer = eawf_model::format::FORMAT_WRITE + 1;
    OpenOptions::new().append(true).open(&stream)?.write_all(
        format!("{{\"kind\": \"segment.open\", \"data\": {{\"format\": {newer}}}}}\n").as_bytes(),
    )?;
    let before = stamp(&fixture.shadow)?;

    assert_eq!(
        fixture.list_refusal(&fixture.shadow).await?,
        "store_format_newer"
    );
    assert_eq!(stamp(&fixture.shadow)?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_leaves_the_registry_alone_and_lets_the_clone_register() -> TestResult {
    let fixture = Fixture::new(false, Duration::from_secs(30 * 60))?;
    let registry_file = fixture.home.join(REGISTRY_FILE);
    let before = fs::read(&registry_file)?;

    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());
    assert_eq!(
        fs::read(&registry_file)?,
        before,
        "registry.json is byte-identical"
    );

    let added = fixture
        .call(
            "repo.add",
            json!({"idempotency_key": "add", "path": fixture.clone}),
        )
        .await?;
    assert_ne!(added["status"], "refused", "{added}");
    let registry = Registry::read(&registry_file)?;
    assert_eq!(registry.repos.len(), 1);
    // The hub registers the main checkout git names, which on Windows
    // lacks the verbatim prefix `fs::canonicalize` gives the fixture.
    assert_eq!(
        registry.repos[CODE].main_root,
        Repo::without_verbatim_prefix(fixture.clone.clone())
    );
    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_skips_a_torn_last_line_in_memory_and_leaves_it_on_disk() -> TestResult
{
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    let stream = fixture.state_stream()?;
    OpenOptions::new()
        .append(true)
        .open(&stream)?
        .write_all(br#"{"seq": 999999, "kind": "task.st"#)?;
    let torn = fs::read(&stream)?;

    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());
    assert_eq!(fs::read(&stream)?, torn, "the torn line stays on disk");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_is_dropped_on_the_next_request_once_its_folder_is_gone() -> TestResult
{
    let fixture = Fixture::new(true, Duration::from_secs(30 * 60))?;
    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());

    let aside = fixture.root.join("aside");
    fs::rename(&fixture.shadow, &aside)?;
    assert_eq!(
        fixture.list_refusal(&fixture.shadow).await?,
        "repo_not_registered",
        "a gone folder is not served from memory"
    );

    // Put back with an empty state stream: a registration kept from
    // before the removal would still answer the imported Milestones.
    fs::rename(&aside, &fixture.shadow)?;
    fs::write(fixture.state_stream()?, "")?;
    assert_eq!(fixture.milestones(&fixture.shadow).await?, BTreeSet::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_registration_is_dropped_after_it_goes_unrequested() -> TestResult {
    let fixture = Fixture::new(true, IDLE_DROP)?;
    assert_eq!(fixture.milestones(&fixture.shadow).await?, milestone_set());

    fs::write(fixture.state_stream()?, "")?;
    // Each look is a request that keeps the registration alive, so the
    // looks leave the idle drop and the sweep room between them.
    let deadline = Instant::now() + PATIENCE;
    loop {
        tokio::time::sleep(IDLE_GAP).await;
        if fixture.milestones(&fixture.shadow).await?.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("the idle registration was never dropped".into());
        }
    }
}
